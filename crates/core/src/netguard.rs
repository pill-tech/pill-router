//! Where the router may send requests: one address classifier and the HTTP
//! client every configured URL is called through.
//!
//! [`OutboundClient`] checks the addresses it connects to, not only the name
//! it was given: its DNS resolver hands the connector nothing but addresses
//! that passed, so a name that changes between a check and a connection
//! gains nothing. The connector never asks a resolver about a host that is
//! an IP address, so those are checked before the request is built. The
//! client follows no redirect and ignores proxy environment variables.
//!
//! What a request may reach depends on its [`Destination`].

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

use crate::config::ProviderNetwork;

/// Longest wait for the name lookup when an API provider is saved.
pub const SAVE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Single addresses that are never a destination, next to the link-local
/// ranges: instance metadata and host services of cloud platforms.
const NEVER_V4: [Ipv4Addr; 2] = [
    Ipv4Addr::new(100, 100, 100, 200),
    Ipv4Addr::new(168, 63, 129, 16),
];
const NEVER_V6: [Ipv6Addr; 4] = [
    Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254),
    Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0023),
    Ipv6Addr::new(0xfd20, 0x00ce, 0, 0, 0, 0, 0, 0x0254),
    Ipv6Addr::new(0xfd00, 0x00c1, 0, 0, 0, 0, 0xa9fe, 0xa9fe),
];

/// The IPv4 addresses an IPv6 address may stand for: IPv4-mapped,
/// IPv4-compatible, IPv4-translated, NAT64 (the well-known prefix, and every
/// layout of the local-use one), 6to4, Teredo (server and client) and ISATAP.
fn embedded_v4(ip: Ipv6Addr) -> Vec<Ipv4Addr> {
    let s = ip.segments();
    let o = ip.octets();
    let at = |a: usize, b: usize, c: usize, d: usize| Ipv4Addr::new(o[a], o[b], o[c], o[d]);
    let low = at(12, 13, 14, 15);
    let mut out = match s {
        [0, 0, 0, 0, 0, 0 | 0xffff, ..]
        | [0, 0, 0, 0, 0xffff, 0, ..]
        | [0x0064, 0xff9b, 0, 0, 0, 0, ..] => vec![low],
        [0x0064, 0xff9b, 1, ..] => vec![at(6, 7, 9, 10), at(7, 9, 10, 11), at(9, 10, 11, 12), low],
        [0x2002, ..] => vec![at(2, 3, 4, 5)],
        [0x2001, 0, ..] => vec![at(4, 5, 6, 7), Ipv4Addr::from(!u32::from(low))],
        _ => Vec::new(),
    };
    if matches!(s[4], 0 | 0x0200) && s[5] == 0x5efe {
        out.push(low);
    }
    out
}

/// fe80::/10
fn is_link_local_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

/// Addresses no request may reach, whatever the destination: link-local
/// ones and the metadata services of cloud platforms, in any IPv6 form that
/// embeds them.
pub fn is_never_allowed(ip: IpAddr) -> bool {
    let v4 = |ip: Ipv4Addr| ip.is_link_local() || NEVER_V4.contains(&ip);
    match ip {
        IpAddr::V4(ip) => v4(ip),
        IpAddr::V6(ip) => {
            is_link_local_v6(ip) || NEVER_V6.contains(&ip) || embedded_v4(ip).into_iter().any(v4)
        }
    }
}

/// Whether `ip` is an address on the public internet, never one that
/// [`is_never_allowed`]. IPv6 addresses that embed an IPv4 one are judged by
/// the IPv4 address they reach.
pub fn is_public_ip(ip: IpAddr) -> bool {
    if is_never_allowed(ip) {
        return false;
    }
    let v6 = match ip {
        IpAddr::V4(v4) => return is_public_v4(v4),
        IpAddr::V6(v6) => v6,
    };
    let s = v6.segments();
    match s {
        // IPv4-mapped, IPv4-compatible, IPv4-translated, NAT64 and 6to4.
        // `::` and `::1` land here too, as non-public `0.0.0.x`.
        [0, 0, 0, 0, 0, 0 | 0xffff, ..]
        | [0, 0, 0, 0, 0xffff, 0, ..]
        | [0x0064, 0xff9b, 0, 0, 0, 0, ..]
        | [0x2002, ..] => embedded_v4(v6).into_iter().all(is_public_v4),
        _ => {
            !(v6.is_multicast()
                || (s[0] == 0x0064 && s[1] == 0xff9b) // local-use NAT64 64:ff9b:1::/48
                || (s[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (s[0] & 0xffc0) == 0xfec0 // site-local fec0::/10 (deprecated)
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x2001 && s[1] == 0x0000) // Teredo 2001::/32
                || (s[0] == 0x0100 && s[1..4] == [0, 0, 0])) // discard 100::/64
                // ISATAP
                && embedded_v4(v6).into_iter().all(is_public_v4)
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || o[0] == 0
        || (o[0] == 100 && (64..=127).contains(&o[1])) // CGNAT 100.64.0.0/10
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        || o[0] >= 240)
}

/// Whether `ip` is on this machine or its own networks (loopback, private,
/// unique local, tailnet): neither public nor [`is_never_allowed`].
pub fn is_local_ip(ip: IpAddr) -> bool {
    !is_public_ip(ip) && !is_never_allowed(ip)
}

/// Why a request was refused before anything was sent. The words never name
/// the address or the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("the address is not a valid http(s) URL with a host")]
    InvalidUrl,
    #[error("the address must not contain a user name or password")]
    UserInfo,
    #[error(
        "the address must be https:// (http:// is only allowed for localhost, 127.0.0.1 or ::1)"
    )]
    NotHttps,
    #[error("the address is link-local or a cloud metadata service, which is never allowed")]
    NeverAllowed,
    #[error(
        "This provider's address leads to a local address, not a public one. If that is right, save the provider again."
    )]
    NotPublic,
}

impl Refusal {
    /// The refusal behind a failed send, when the resolver made it.
    pub fn find(e: &reqwest::Error) -> Option<Self> {
        let mut next = std::error::Error::source(e);
        while let Some(e) = next {
            if let Some(r) = e.downcast_ref::<Refusal>() {
                return Some(*r);
            }
            next = e.source();
        }
        None
    }
}

/// `e` in words: the [`Refusal`] behind it, else its own, without the URL.
pub fn error_text(e: reqwest::Error) -> String {
    match Refusal::find(&e) {
        Some(why) => why.to_string(),
        None => e.without_url().to_string(),
    }
}

/// What a request may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    /// Any address but the never-allowed ones.
    Any,
    /// Public addresses only.
    PublicOnly,
    /// An endpoint that gets account tokens or sign-in codes: as [`Self::Any`],
    /// but `https://`, or `http://` to this machine only.
    Account,
}

impl Destination {
    /// Parse `raw` and check all that needs no name lookup.
    pub fn check(self, raw: &str) -> Result<Url, Refusal> {
        let url = Url::parse(raw).map_err(|_| Refusal::InvalidUrl)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Refusal::InvalidUrl);
        }
        let host = url.host().ok_or(Refusal::InvalidUrl)?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Refusal::UserInfo);
        }
        if let Some(ip) = literal(&host) {
            self.reach(&url).admit(vec![ip])?;
        }
        if self == Destination::Account && url.scheme() == "http" && !is_loopback_host(&host) {
            return Err(Refusal::NotHttps);
        }
        Ok(url)
    }

    /// The addresses a request to `url` may be sent to.
    fn reach(self, url: &Url) -> Reach {
        match self {
            Destination::Account if url.scheme() == "http" => Reach::Loopback,
            Destination::Any | Destination::Account => Reach::Any,
            Destination::PublicOnly => Reach::Public,
        }
    }
}

/// Which addresses a connection may be opened to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Any,
    /// This machine only, whatever the name `localhost` leads to.
    Loopback,
    Public,
}

impl Reach {
    /// The addresses among a host's `ips` to connect to. One that is not
    /// allowed refuses them all, except that link-local IPv6 ones are left
    /// out where local addresses are fine: names on a local network often
    /// have one beside the address that is meant.
    fn admit(self, mut ips: Vec<IpAddr>) -> Result<Vec<IpAddr>, Refusal> {
        if self != Reach::Public && !ips.is_empty() {
            ips.retain(|ip| !matches!(ip, IpAddr::V6(ip) if is_link_local_v6(*ip)));
            if ips.is_empty() {
                return Err(Refusal::NeverAllowed);
            }
        }
        if ips.iter().any(|ip| is_never_allowed(*ip)) {
            return Err(Refusal::NeverAllowed);
        }
        match self {
            Reach::Loopback if !ips.iter().all(IpAddr::is_loopback) => Err(Refusal::NotHttps),
            Reach::Public if !ips.iter().all(|ip| is_public_ip(*ip)) => Err(Refusal::NotPublic),
            _ => Ok(ips),
        }
    }
}

fn literal<S>(host: &Host<S>) -> Option<IpAddr> {
    match host {
        Host::Domain(_) => None,
        Host::Ipv4(ip) => Some(IpAddr::V4(*ip)),
        Host::Ipv6(ip) => Some(IpAddr::V6(*ip)),
    }
}

/// `localhost`, or a loopback address.
pub(crate) fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// The answer of a [`HostLookup`].
pub type LookupFuture = Pin<Box<dyn Future<Output = std::io::Result<Vec<IpAddr>>> + Send>>;

/// Turns a host name into addresses.
pub trait HostLookup: Send + Sync {
    fn lookup(&self, host: &str) -> LookupFuture;
}

/// The operating system's resolver.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemLookup;

impl HostLookup for SystemLookup {
    fn lookup(&self, host: &str) -> LookupFuture {
        let host = host.to_string();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), 0)).await?;
            Ok(addrs.map(|a| a.ip()).collect())
        })
    }
}

/// Gives a connector only addresses in its reach.
struct GuardedResolver {
    lookup: Arc<dyn HostLookup>,
    reach: Reach,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let (found, reach) = (self.lookup.lookup(name.as_str()), self.reach);
        Box::pin(async move {
            let ips = reach.admit(found.await?)?;
            // Port 0: the connector uses the URL's.
            let addrs: Addrs = Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}

/// The HTTP client for every configured URL (see the module docs). Cheap to
/// clone.
#[derive(Clone)]
pub struct OutboundClient {
    // One client per `Reach`, each with a connection pool of its own: a
    // request must never reuse a connection opened under a looser rule.
    any: reqwest::Client,
    loopback: reqwest::Client,
    public: reqwest::Client,
    lookup: Arc<dyn HostLookup>,
}

impl std::fmt::Debug for OutboundClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundClient").finish_non_exhaustive()
    }
}

impl OutboundClient {
    pub fn new(connect_timeout: Duration) -> Self {
        Self::with_lookup(connect_timeout, Arc::new(SystemLookup))
    }

    /// As [`Self::new`], with names looked up by `lookup`.
    pub fn with_lookup(connect_timeout: Duration, lookup: Arc<dyn HostLookup>) -> Self {
        let build = |reach| {
            reqwest::Client::builder()
                .connect_timeout(connect_timeout)
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .dns_resolver(Arc::new(GuardedResolver {
                    lookup: lookup.clone(),
                    reach,
                }))
                .build()
                .expect("http client")
        };
        Self {
            any: build(Reach::Any),
            loopback: build(Reach::Loopback),
            public: build(Reach::Public),
            lookup,
        }
    }

    pub fn get(
        &self,
        to: Destination,
        url: impl AsRef<str>,
    ) -> Result<reqwest::RequestBuilder, Refusal> {
        self.request(reqwest::Method::GET, to, url.as_ref())
    }

    pub fn post(
        &self,
        to: Destination,
        url: impl AsRef<str>,
    ) -> Result<reqwest::RequestBuilder, Refusal> {
        self.request(reqwest::Method::POST, to, url.as_ref())
    }

    fn request(
        &self,
        method: reqwest::Method,
        to: Destination,
        url: &str,
    ) -> Result<reqwest::RequestBuilder, Refusal> {
        let url = to.check(url)?;
        let client = match to.reach(&url) {
            Reach::Any => &self.any,
            Reach::Loopback => &self.loopback,
            Reach::Public => &self.public,
        };
        Ok(client.request(method, url))
    }

    /// The mark an API provider at `base_url` is saved with: `Local` when any
    /// of its addresses is on this machine or its networks, else `Public`. A
    /// name that cannot be looked up in [`SAVE_LOOKUP_TIMEOUT`] is `Public`,
    /// the stricter one.
    pub async fn provider_network(&self, base_url: &Url) -> ProviderNetwork {
        let ips = match base_url.host() {
            Some(host) if is_loopback_host(&host) => return ProviderNetwork::Local,
            Some(Host::Domain(name)) => {
                match tokio::time::timeout(SAVE_LOOKUP_TIMEOUT, self.lookup.lookup(name)).await {
                    Ok(Ok(ips)) => ips,
                    Ok(Err(_)) | Err(_) => Vec::new(),
                }
            }
            Some(host) => literal(&host).into_iter().collect(),
            None => Vec::new(),
        };
        if ips.into_iter().any(is_local_ip) {
            ProviderNetwork::Local
        } else {
            ProviderNetwork::Public
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn never_allowed_addresses_in_every_form() {
        for s in [
            "169.254.0.0",
            "169.254.169.254",
            "169.254.255.255",
            "100.100.100.200",
            "168.63.129.16",
            "fe80::1",
            "febf::1",
            "fd00:ec2::254",
            "fd00:ec2::23",
            "fd20:ce::254",
            "fd00:c1::a9fe:a9fe",
            // IPv4-mapped, -compatible and -translated.
            "::ffff:169.254.169.254",
            "::169.254.169.254",
            "::ffff:0:169.254.169.254",
            "::ffff:100.100.100.200",
            "::ffff:168.63.129.16",
            // NAT64: well-known prefix, then the local-use one as /96, /48,
            // /56 and /64.
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::6464:64c8",
            "64:ff9b:1::a9fe:a9fe",
            "64:ff9b:1:a9fe:a9:fe00::",
            "64:ff9b:1:a9:fe:a9fe::",
            "64:ff9b:1:0:a9:fea9:fe00:0",
            // 6to4, Teredo (server, client), ISATAP.
            "2002:a9fe:a9fe::1",
            "2002:a83f:8110::1",
            "2001:0:a9fe:a9fe::1",
            "2001:0:808:808:0:0:5601:5601",
            "2606:4700::5efe:a9fe:a9fe",
            "2606:4700::200:5efe:a9fe:a9fe",
        ] {
            assert!(is_never_allowed(ip(s)), "{s}");
            assert!(!is_local_ip(ip(s)), "{s}");
            assert!(!is_public_ip(ip(s)), "{s}");
        }
        for s in [
            "100.64.0.1",
            "100.100.100.199",
            "100.100.100.201",
            "168.63.129.15",
            "168.63.129.17",
            "169.253.255.255",
            "169.255.0.0",
            "192.168.1.10",
            "10.0.0.5",
            "172.16.0.1",
            "127.0.0.1",
            "0.0.0.0",
            "8.8.8.8",
            "::1",
            "::",
            "fd00::1",
            "fd00:ec2::253",
            "fd00:ec2::22",
            "fd00:ec2::24",
            "fd20:ce::253",
            "fd20:ce::255",
            "fd20:cd::254",
            "fd00:c1::a9fe:a9fd",
            "fd00:c2::a9fe:a9fe",
            "fd7a:115c:a1e0::1",
            "fec0::1",
            "::ffff:127.0.0.1",
            "64:ff9b::808:808",
            "2002:c0a8:0101::1",
            "2606:4700::1111",
        ] {
            assert!(!is_never_allowed(ip(s)), "{s}");
        }
    }

    #[test]
    fn local_and_public_addresses() {
        for s in [
            "127.0.0.1",
            "10.0.0.5",
            "172.31.0.1",
            "192.168.1.10",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "::ffff:192.168.1.10",
            "::ffff:0:10.0.0.1",
            "fd00:ec2::24",
            "fd20:ce::253",
            "fd00:c1::a9fe:a9fd",
            "2606:4700::5efe:10.0.0.1",
            "2606:4700::200:5efe:192.168.1.10",
        ] {
            assert!(is_local_ip(ip(s)), "{s}");
            assert!(!is_public_ip(ip(s)), "{s}");
        }
        for s in [
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:0808:0808::1",
            "2606:4700::5efe:8.8.8.8",
        ] {
            assert!(is_public_ip(ip(s)), "{s}");
            assert!(!is_local_ip(ip(s)), "{s}");
        }
        for s in ["ff02::1", "2001:db8::1", "100::1", "64:ff9b:1::808:808"] {
            assert!(!is_public_ip(ip(s)), "{s}");
        }
    }

    #[test]
    fn urls_are_checked_by_destination() {
        use Destination::*;
        let refused = |to: Destination, url: &str| to.check(url).err();
        for url in [
            "",
            "not a url",
            "ftp://h.example/x",
            "https://",
            "h.example",
        ] {
            assert_eq!(refused(Any, url), Some(Refusal::InvalidUrl), "{url}");
        }
        for url in [
            "https://u@h.example/",
            "https://u:p@h.example/",
            "https://:p@h.example/",
        ] {
            assert_eq!(refused(Any, url), Some(Refusal::UserInfo), "{url}");
        }
        // Every spelling of an IPv4 address is one address.
        for url in [
            "http://169.254.169.254/x",
            "http://169.254.169.254./x",
            "http://2852039166/x",
            "http://0xa9fea9fe/x",
            "http://0251.0376.0251.0376/x",
            "http://169.254.43518/x",
            "https://[::ffff:a9fe:a9fe]/x",
            "https://[fe80::1]:8443/x",
        ] {
            for to in [Any, PublicOnly, Account] {
                assert_eq!(refused(to, url), Some(Refusal::NeverAllowed), "{url}");
            }
        }
        for url in [
            "http://127.0.0.1:9/v1",
            "http://192.168.1.10/v1",
            "http://100.64.0.1/v1",
        ] {
            assert_eq!(refused(Any, url), None, "{url}");
            assert_eq!(refused(PublicOnly, url), Some(Refusal::NotPublic), "{url}");
        }
        assert_eq!(refused(PublicOnly, "http://8.8.8.8/v1"), None);
        for url in [
            "https://h.example/token?x=1",
            "https://192.168.1.10/token",
            "http://127.0.0.1:9/token",
            "http://[::1]:9/token",
            "http://localhost:9/token",
        ] {
            assert_eq!(refused(Account, url), None, "{url}");
        }
        for url in ["http://h.example/token", "http://192.168.1.10/token"] {
            assert_eq!(refused(Account, url), Some(Refusal::NotHttps), "{url}");
        }
    }

    struct Answers(Vec<IpAddr>);

    impl HostLookup for Answers {
        fn lookup(&self, _: &str) -> LookupFuture {
            let ips = self.0.clone();
            Box::pin(async move { Ok(ips) })
        }
    }

    fn client(ips: &[&str]) -> OutboundClient {
        let ips = ips.iter().map(|s| ip(s)).collect();
        OutboundClient::with_lookup(Duration::from_secs(5), Arc::new(Answers(ips)))
    }

    /// A server on loopback that answers `200` and counts its connections.
    async fn server() -> (u16, Arc<AtomicUsize>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let seen = hits.clone();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while c.read(&mut buf).await.is_ok_and(|n| n > 0) {
                        let _ = c
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                            .await;
                    }
                });
            }
        });
        (port, hits)
    }

    #[tokio::test]
    async fn names_are_judged_by_the_addresses_connected_to() {
        let (port, hits) = server().await;
        let url = format!("http://api.example.test:{port}/v1");
        let http = client(&["127.0.0.1"]);

        let r = http.get(Destination::Any, &url).unwrap().send().await;
        assert_eq!(r.unwrap().status(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // The same name for a public-only request: no new connection, and
        // not the open one either.
        let e = http
            .post(Destination::PublicOnly, &url)
            .unwrap()
            .send()
            .await
            .unwrap_err();
        assert!(e.is_connect(), "{e:?}");
        assert_eq!(Refusal::find(&e), Some(Refusal::NotPublic));
        assert_eq!(error_text(e), Refusal::NotPublic.to_string());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // One address that is never allowed refuses the whole name.
        let http = client(&["127.0.0.1", "169.254.169.254"]);
        for to in [Destination::Any, Destination::PublicOnly] {
            let e = http.get(to, &url).unwrap().send().await.unwrap_err();
            assert_eq!(Refusal::find(&e), Some(Refusal::NeverAllowed), "{to:?}");
        }
        // One local address does for a public-only request.
        let http = client(&["8.8.8.8", "127.0.0.1"]);
        let e = http
            .get(Destination::PublicOnly, &url)
            .unwrap()
            .send()
            .await
            .unwrap_err();
        assert_eq!(Refusal::find(&e), Some(Refusal::NotPublic));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn link_local_answers_are_left_out_where_local_ones_are_fine() {
        let ips = |all: &[&str]| -> Vec<IpAddr> { all.iter().map(|s| ip(s)).collect() };
        for reach in [Reach::Any, Reach::Loopback] {
            let got = reach.admit(ips(&["fe80::1c", "127.0.0.1", "fe80::1", "::1"]));
            assert_eq!(got, Ok(ips(&["127.0.0.1", "::1"])), "{reach:?}");
            for refused in [
                &["fe80::1"][..],
                &["127.0.0.1", "169.254.169.254"],
                &["fe80::1", "127.0.0.1", "fd00:ec2::254"],
                &["127.0.0.1", "::ffff:169.254.0.1"],
            ] {
                let got = reach.admit(ips(refused));
                assert_eq!(got, Err(Refusal::NeverAllowed), "{reach:?} {refused:?}");
            }
        }
        for refused in [&["8.8.8.8", "fe80::1"][..], &["fe80::1"]] {
            let got = Reach::Public.admit(ips(refused));
            assert_eq!(got, Err(Refusal::NeverAllowed), "{refused:?}");
        }
        assert_eq!(
            Reach::Loopback.admit(ips(&["127.0.0.1", "192.168.1.10"])),
            Err(Refusal::NotHttps)
        );
        // A name with no address fails as it always did, in the connector.
        assert_eq!(Reach::Any.admit(Vec::new()), Ok(Vec::new()));
    }

    #[tokio::test]
    async fn plain_http_account_requests_stay_on_this_machine() {
        let (port, hits) = server().await;
        let url = format!("http://localhost:{port}/token");
        // Another kind of request leaves a connection open to reuse.
        let http = client(&["127.0.0.1", "192.168.1.10"]);
        let r = http.get(Destination::Any, &url).unwrap().send().await;
        assert_eq!(r.unwrap().text().await.unwrap(), "ok");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        for ips in [&["127.0.0.1", "192.168.1.10"][..], &["192.168.1.10"]] {
            let http = if ips.len() == 2 {
                http.clone()
            } else {
                client(ips)
            };
            let sent = http.post(Destination::Account, &url).unwrap().send().await;
            let e = sent.unwrap_err();
            assert_eq!(Refusal::find(&e), Some(Refusal::NotHttps), "{ips:?}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let http = client(&["127.0.0.1", "fe80::1"]);
        let r = http.post(Destination::Account, &url).unwrap().send().await;
        assert_eq!(r.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn an_error_text_never_holds_the_url() {
        // Nothing listens there: bound, then closed.
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let url = format!("http://api.example.test:{port}/some/path?key=value");
        let sent = client(&["127.0.0.1"]).get(Destination::Any, url);
        let e = sent.unwrap().send().await.unwrap_err();
        assert!(e.to_string().contains("example.test"), "{e}");
        let text = error_text(e);
        for part in ["example", &port.to_string(), "path", "key", "value"] {
            assert!(!text.contains(part), "{text}");
        }
    }

    /// Never answers.
    struct Silent;

    impl HostLookup for Silent {
        fn lookup(&self, _: &str) -> LookupFuture {
            Box::pin(std::future::pending())
        }
    }

    /// Fails every lookup.
    struct Failing;

    impl HostLookup for Failing {
        fn lookup(&self, _: &str) -> LookupFuture {
            Box::pin(async { Err(std::io::Error::other("no such host")) })
        }
    }

    #[tokio::test]
    async fn providers_are_marked_by_their_addresses() {
        async fn mark(http: &OutboundClient, url: &str) -> ProviderNetwork {
            http.provider_network(&Url::parse(url).unwrap()).await
        }
        let failing = OutboundClient::with_lookup(Duration::from_secs(5), Arc::new(Failing));
        for url in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:11434/v1",
            "http://0.0.0.0:11434/v1",
            "http://192.168.1.10/v1",
            "http://100.64.0.1/v1",
            "http://[fd00::1]/v1",
        ] {
            assert_eq!(mark(&failing, url).await, ProviderNetwork::Local, "{url}");
        }
        assert_eq!(
            mark(&failing, "http://8.8.8.8/v1").await,
            ProviderNetwork::Public
        );
        let name = "https://api.example.test/v1";
        assert_eq!(mark(&failing, name).await, ProviderNetwork::Public);
        for (ips, want) in [
            (&["8.8.8.8", "2606:4700::1111"][..], ProviderNetwork::Public),
            (&["8.8.8.8", "10.0.0.5"][..], ProviderNetwork::Local),
            (&["100.64.0.1"][..], ProviderNetwork::Local),
            (&["192.168.1.10", "fe80::1c"][..], ProviderNetwork::Local),
            (&["fe80::1c"][..], ProviderNetwork::Public),
            (&["169.254.169.254"][..], ProviderNetwork::Public),
            (&[][..], ProviderNetwork::Public),
        ] {
            assert_eq!(mark(&client(ips), name).await, want, "{ips:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_lookup_that_never_answers_marks_public() {
        let http = OutboundClient::with_lookup(Duration::from_secs(5), Arc::new(Silent));
        let url = Url::parse("https://api.example.test/v1").unwrap();
        let started = tokio::time::Instant::now();
        assert_eq!(http.provider_network(&url).await, ProviderNetwork::Public);
        assert_eq!(started.elapsed(), SAVE_LOOKUP_TIMEOUT);
    }
}
