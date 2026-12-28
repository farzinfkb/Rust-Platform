//! Who sent a request, worked out from the connection and the proxies in front of the server.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    str::FromStr,
    sync::Arc,
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};
use ipnet::{IpNet, Ipv4Net};

const FORWARDED_FOR: &str = "x-forwarded-for";

/// Networks whose addresses are private or local: loopback, RFC 1918 and the unique local IPv6 addresses.
const PRIVATE: [&str; 6] = [
    "127.0.0.0/8",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "::1/128",
    "fc00::/7",
];

/// The addresses of the reverse proxies whose `X-Forwarded-For` is believed.
///
/// Only a proxy that is named here is believed, so what a client writes into the header itself never counts: the
/// address is the first one, from the connection back, that is not a trusted proxy.
///
/// ```
/// use axum::http::HeaderMap;
/// use kit_http::TrustedProxies;
///
/// # fn main() -> Result<(), kit_http::InvalidNetwork> {
/// let proxies = TrustedProxies::only(["10.0.0.0/8"])?;
/// let mut headers = HeaderMap::new();
/// // The client claims to be 192.0.2.1; the proxy adds the address it was called from.
/// headers.insert("x-forwarded-for", "192.0.2.1, 203.0.113.7".parse().expect("a header"));
///
/// let through_proxy = proxies.client("10.0.0.2".parse().expect("an address"), &headers);
/// assert_eq!(through_proxy.to_string(), "203.0.113.7");
/// let direct = proxies.client("198.51.100.4".parse().expect("an address"), &headers);
/// assert_eq!(direct.to_string(), "198.51.100.4");
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedProxies(Arc<[IpNet]>);

impl TrustedProxies {
    /// Proxies on private and local addresses: right when the server can be reached from the internet only through
    /// them. In a private network with other people in it, name the proxies with [`only`](Self::only).
    #[must_use]
    pub fn private_networks() -> Self {
        // A test checks that each of them is a network.
        Self(PRIVATE.iter().filter_map(|n| network(n).ok()).collect())
    }

    /// These proxies and no others: addresses (`192.0.2.7`) or networks (`192.0.2.0/24`). With an empty list
    /// the address of the connection is always the client.
    ///
    /// # Errors
    /// The first entry that is neither.
    pub fn only<T: AsRef<str>>(
        networks: impl IntoIterator<Item = T>,
    ) -> Result<Self, InvalidNetwork> {
        networks
            .into_iter()
            .map(|n| network(n.as_ref()))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    fn trusts(&self, address: IpAddr) -> bool {
        self.0.iter().any(|n| n.contains(&address))
    }

    /// The address of the client: `peer`, the other end of the connection, or what trusted proxies say about whom
    /// they were called by. An IPv4 address in IPv6 form is given as IPv4.
    ///
    /// When every address is a trusted proxy, it is the one furthest from the server. An entry that is no address
    /// ends the search at the proxy that sent it, so that clients whose address is unknown share one limit.
    #[must_use]
    pub fn client(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let mut client = peer.to_canonical();
        // Several headers are one list in the order in which they stand.
        let lines = headers.get_all(FORWARDED_FOR).iter().rev();
        for line in lines {
            let Ok(line) = line.to_str() else {
                return client;
            };
            for entry in line.rsplit(',') {
                if !self.trusts(client) {
                    return client;
                }
                let Some(before) = address(entry) else {
                    return client;
                };
                client = before;
            }
        }
        client
    }
}

/// An address as a proxy writes it, some with the port.
fn address(entry: &str) -> Option<IpAddr> {
    let entry = entry.trim();
    let plain = entry
        .strip_prefix('[')
        .and_then(|e| e.strip_suffix(']'))
        .unwrap_or(entry);
    IpAddr::from_str(plain)
        .or_else(|_| SocketAddr::from_str(entry).map(|a| a.ip()))
        .ok()
        .map(|a| a.to_canonical())
}

fn network(text: &str) -> Result<IpNet, InvalidNetwork> {
    let text = text.trim();
    IpNet::from_str(text)
        .or_else(|_| IpAddr::from_str(text).map(IpNet::from))
        .map(canonical)
        .map_err(|_| InvalidNetwork(text.to_owned()))
}

/// An IPv4 network that is written as an IPv6 one (`::ffff:10.0.0.0/104`) in the form its addresses are compared in.
fn canonical(net: IpNet) -> IpNet {
    let IpNet::V6(v6) = net else { return net };
    let prefix = v6.prefix_len().checked_sub(96);
    match (v6.addr().to_ipv4_mapped(), prefix) {
        (Some(v4), Some(prefix)) => Ipv4Net::new(v4, prefix).map_or(net, IpNet::V4),
        _ => net,
    }
}

/// The text that is neither an address nor a network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidNetwork(String);

impl fmt::Display for InvalidNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not an IP address or network", self.0)
    }
}

impl std::error::Error for InvalidNetwork {}

/// The state of [`set_client_address`].
#[derive(Debug, Clone)]
pub struct ClientAddress {
    proxies: TrustedProxies,
    header: HeaderName,
}

impl ClientAddress {
    /// Writes the address into `header`: the name that the modules get as the header with the client's address,
    /// such as `x-real-ip`.
    #[must_use]
    pub fn new(proxies: TrustedProxies, header: HeaderName) -> Self {
        Self { proxies, header }
    }
}

/// Middleware that puts the client's address into a header, in place of whatever the request had there. The modules
/// read that header with [`client_ip`](crate::client_ip), so they need no proxy that sets it.
///
/// Make it the outermost layer that looks at addresses, and serve the router with
/// `into_make_service_with_connect_info::<SocketAddr>()`. Without the address of the connection the header is only
/// removed, and every client is `"unknown"`.
///
/// ```
/// use std::net::SocketAddr;
/// use axum::{Router, http::HeaderName, middleware::from_fn_with_state, routing::get};
/// use kit_http::{ClientAddress, TrustedProxies, set_client_address};
///
/// let address = ClientAddress::new(
///     TrustedProxies::private_networks(),
///     HeaderName::from_static("x-real-ip"),
/// );
/// let app: Router = Router::new()
///     .route("/", get(|| async { "ok" }))
///     .layer(from_fn_with_state(address, set_client_address));
/// let service = app.into_make_service_with_connect_info::<SocketAddr>();
/// # let _ = service;
/// ```
pub async fn set_client_address(
    State(address): State<ClientAddress>,
    mut req: Request,
    next: Next,
) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>();
    let client = peer.map(|p| address.proxies.client(p.0.ip(), req.headers()));
    let value = client.and_then(|c| HeaderValue::from_str(&c.to_string()).ok());
    match value {
        Some(value) => {
            req.headers_mut().insert(address.header, value);
        }
        None => {
            tracing::error!("the server does not know the address of the connection");
            req.headers_mut().remove(address.header);
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, middleware::from_fn_with_state, routing::get};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn ip(text: &str) -> IpAddr {
        text.parse().expect("address")
    }

    fn forwarded(lines: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for line in lines {
            let value = HeaderValue::from_bytes(line.as_bytes()).expect("header");
            headers.append(FORWARDED_FOR, value);
        }
        headers
    }

    #[test]
    fn only_trusted_proxies_are_believed() {
        let proxies = TrustedProxies::private_networks();
        assert_eq!(proxies, TrustedProxies::only(PRIVATE).expect("networks"));
        for (peer, lines, want) in [
            // No proxy: whatever the header says.
            ("203.0.113.7", &["192.0.2.1"][..], "203.0.113.7"),
            ("10.0.0.2", &[], "10.0.0.2"),
            ("10.0.0.2", &["203.0.113.7"], "203.0.113.7"),
            // The client wrote the first entry itself.
            ("10.0.0.2", &["192.0.2.1, 203.0.113.7"], "203.0.113.7"),
            ("10.0.0.2", &["127.0.0.1, 203.0.113.7"], "203.0.113.7"),
            // A chain of proxies, in one line and in two.
            ("::1", &["203.0.113.7, 10.0.0.9,172.16.4.4"], "203.0.113.7"),
            (
                "::1",
                &["192.0.2.1, 203.0.113.7", "10.0.0.9"],
                "203.0.113.7",
            ),
            // Everybody is trusted: the furthest.
            ("10.0.0.2", &["192.168.1.5, 10.0.0.9"], "192.168.1.5"),
            // What cannot be read ends the search.
            ("10.0.0.2", &["203.0.113.7, unknown"], "10.0.0.2"),
            ("10.0.0.2", &["203.0.113.7, "], "10.0.0.2"),
            ("10.0.0.2", &["203.0.113.7", "\u{e9}"], "10.0.0.2"),
            // Ports, brackets and mapped addresses.
            ("10.0.0.2", &["203.0.113.7:5123"], "203.0.113.7"),
            ("10.0.0.2", &["[2001:db8::7]:5123"], "2001:db8::7"),
            ("10.0.0.2", &["[2001:db8::7]"], "2001:db8::7"),
            ("::ffff:10.0.0.2", &["::ffff:203.0.113.7"], "203.0.113.7"),
        ] {
            let got = proxies.client(ip(peer), &forwarded(lines));
            assert_eq!(got, ip(want), "{peer} {lines:?}");
        }
    }

    #[test]
    fn an_ipv4_network_may_be_written_as_ipv6() {
        let headers = forwarded(&["203.0.113.7"]);
        for written in ["::ffff:10.0.0.2", "::ffff:10.0.0.0/104"] {
            let proxies = TrustedProxies::only([written]).expect("networks");
            assert_eq!(proxies.client(ip("10.0.0.2"), &headers), ip("203.0.113.7"));
        }
    }

    #[test]
    fn a_list_replaces_the_private_networks() {
        let proxies = TrustedProxies::only(["192.0.2.7", " 198.51.100.0/24 "]).expect("networks");
        let headers = forwarded(&["203.0.113.7"]);
        assert_eq!(proxies.client(ip("192.0.2.7"), &headers), ip("203.0.113.7"));
        assert_eq!(
            proxies.client(ip("198.51.100.9"), &headers),
            ip("203.0.113.7")
        );
        for other in ["192.0.2.8", "10.0.0.2", "::1"] {
            assert_eq!(proxies.client(ip(other), &headers), ip(other));
        }
        let nobody = TrustedProxies::only::<&str>([]).expect("empty");
        assert_eq!(nobody.client(ip("127.0.0.1"), &headers), ip("127.0.0.1"));

        let refused = TrustedProxies::only(["10.0.0.0/8", "proxy.internal"]).expect_err("a name");
        assert_eq!(
            refused.to_string(),
            r#""proxy.internal" is not an IP address or network"#
        );
        assert!(TrustedProxies::only(["10.0.0.0/33"]).is_err());
    }

    #[tokio::test]
    async fn the_header_is_what_the_connection_says() {
        let header = HeaderName::from_static("x-real-ip");
        let address = ClientAddress::new(TrustedProxies::private_networks(), header);
        let seen = |headers: HeaderMap| async move { crate::client_ip(&headers, "x-real-ip") };
        let app: Router = Router::new()
            .route("/", get(seen))
            .layer(from_fn_with_state(address, set_client_address));
        for (peer, want) in [
            (Some("10.0.0.2:9"), "203.0.113.7"),
            (Some("198.51.100.4:9"), "198.51.100.4"),
            (None, "unknown"),
        ] {
            // The client tries to choose its address, twice.
            let mut req = Request::get("/")
                .header("x-real-ip", "192.0.2.1")
                .header("x-real-ip", "192.0.2.2")
                .header(FORWARDED_FOR, "203.0.113.7")
                .body(Body::empty())
                .expect("request");
            if let Some(peer) = peer {
                let peer: SocketAddr = peer.parse().expect("peer");
                req.extensions_mut().insert(ConnectInfo(peer));
            }
            let resp = app.clone().oneshot(req).await.expect("response");
            let body = resp.into_body().collect().await.expect("body").to_bytes();
            assert_eq!(body, want, "{peer:?}");
        }
    }
}
