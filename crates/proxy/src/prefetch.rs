//! SSRF-safe remote image prefetch (URL -> base64) for upstreams that cannot
//! fetch remote images themselves.

use base64::Engine;
use futures::StreamExt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use thiserror::Error;
use url::Url;

use crate::canonical::{CanonicalRequest, ImageSource};

#[derive(Debug, Error, PartialEq)]
pub enum PrefetchError {
    #[error("scheme `{0}` is not allowed (http/https only)")]
    Scheme(String),
    #[error("destination {0} is a private, loopback or link-local address")]
    PrivateAddress(String),
    #[error("invalid url: {0}")]
    InvalidUrl(String),
    #[error("dns resolution failed for {0}")]
    Dns(String),
    #[error("image exceeds {0} bytes")]
    TooLarge(usize),
    #[error("request has more than {0} remote images")]
    TooManyImages(usize),
    #[error("remote images exceed {0} bytes in total")]
    TotalTooLarge(usize),
    #[error("fetch failed: {0}")]
    Fetch(String),
}

/// Bounded, SSRF-safe fetcher.
#[derive(Debug, Clone)]
pub struct ImageFetcher {
    /// Per-image byte cap.
    pub max_bytes: usize,
    /// Max remote images fetched for one request.
    pub max_images: usize,
    /// Cap on the decoded bytes of all images fetched for one request.
    pub max_total_bytes: usize,
    pub timeout: Duration,
    /// Allow loopback/private destinations (tests and trusted local setups only).
    pub allow_private: bool,
}

impl Default for ImageFetcher {
    fn default() -> Self {
        Self {
            max_bytes: 20 * 1024 * 1024,
            max_images: 16,
            max_total_bytes: 48 * 1024 * 1024,
            timeout: Duration::from_secs(15),
            allow_private: false,
        }
    }
}

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let seg = v6.segments();
            // Embedded IPv4 forms are judged by the IPv4 address they reach.
            // NAT64 well-known prefix 64:ff9b::/96 (and local-use 64:ff9b:1::/48).
            if seg[0] == 0x0064 && seg[1] == 0xff9b {
                if seg[2..6] == [0, 0, 0, 0] {
                    return is_public_v4(Ipv4Addr::new(
                        (seg[6] >> 8) as u8,
                        seg[6] as u8,
                        (seg[7] >> 8) as u8,
                        seg[7] as u8,
                    ));
                }
                return false;
            }
            // 6to4 2002::/16 carries an IPv4 address in bits 16..48.
            if seg[0] == 0x2002 {
                return is_public_v4(Ipv4Addr::new(
                    (seg[1] >> 8) as u8,
                    seg[1] as u8,
                    (seg[2] >> 8) as u8,
                    seg[2] as u8,
                ));
            }
            // Deprecated IPv4-compatible ::a.b.c.d.
            if seg[0..6] == [0, 0, 0, 0, 0, 0] && !v6.is_loopback() && !v6.is_unspecified() {
                return is_public_v4(Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                ));
            }
            let seg0 = seg[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (seg0 & 0xffc0) == 0xfec0 // site-local fec0::/10 (deprecated)
                || (seg0 == 0x2001 && seg[1] == 0x0db8) // documentation
                || (seg0 == 0x2001 && seg[1] == 0x0000) // Teredo 2001::/32
                || (seg0 == 0x0100 && seg[1..4] == [0, 0, 0])) // discard 100::/64
                && v6 != Ipv6Addr::UNSPECIFIED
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

impl ImageFetcher {
    /// Validate scheme and destination, returning the vetted socket address.
    pub async fn vet(&self, raw: &str) -> Result<(Url, SocketAddr), PrefetchError> {
        let url = Url::parse(raw).map_err(|e| PrefetchError::InvalidUrl(e.to_string()))?;
        match url.scheme() {
            "http" | "https" => {}
            other => return Err(PrefetchError::Scheme(other.to_string())),
        }
        let host = url
            .host_str()
            .ok_or_else(|| PrefetchError::InvalidUrl("missing host".into()))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| PrefetchError::Dns(host.clone()))?
                .collect(),
        };
        if addrs.is_empty() {
            return Err(PrefetchError::Dns(host));
        }
        if !self.allow_private {
            if let Some(bad) = addrs.iter().find(|a| !is_public_ip(a.ip())) {
                return Err(PrefetchError::PrivateAddress(bad.ip().to_string()));
            }
        }
        Ok((url, addrs[0]))
    }

    /// Fetch an image and return `(media_type, base64)`.
    pub async fn fetch_base64(&self, raw: &str) -> Result<(String, String), PrefetchError> {
        let (url, addr) = self.vet(raw).await?;
        let host = url.host_str().unwrap_or_default().to_string();
        // Pin the connection to the vetted address so DNS cannot be rebound in between.
        let client = reqwest::Client::builder()
            .resolve(&host, addr)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.timeout)
            .build()
            .map_err(|e| PrefetchError::Fetch(e.to_string()))?;
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|e| PrefetchError::Fetch(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(PrefetchError::Fetch(format!("status {}", resp.status())));
        }
        if resp
            .content_length()
            .is_some_and(|l| l as usize > self.max_bytes)
        {
            return Err(PrefetchError::TooLarge(self.max_bytes));
        }
        let media_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
            .filter(|s| s.starts_with("image/"))
            .unwrap_or_else(|| "image/png".to_string());
        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| PrefetchError::Fetch(e.to_string()))?;
            if body.len() + chunk.len() > self.max_bytes {
                return Err(PrefetchError::TooLarge(self.max_bytes));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((
            media_type,
            base64::engine::general_purpose::STANDARD.encode(body),
        ))
    }

    /// Inline every remote image URL in the request. `data:` URLs are decoded in place.
    pub async fn inline_images(&self, req: &mut CanonicalRequest) -> Result<usize, PrefetchError> {
        let mut n = 0;
        let mut total = 0usize;
        for src in req.images_mut() {
            if let ImageSource::Url { url } = src {
                let parsed = ImageSource::from_url(url);
                if matches!(parsed, ImageSource::Base64 { .. }) {
                    *src = parsed;
                    continue;
                }
                if n >= self.max_images {
                    return Err(PrefetchError::TooManyImages(self.max_images));
                }
                let (media_type, data) = self.fetch_base64(url).await?;
                // base64 is 4/3 of the raw size.
                total += data.len() / 4 * 3;
                if total > self.max_total_bytes {
                    return Err(PrefetchError::TotalTooLarge(self.max_total_bytes));
                }
                *src = ImageSource::Base64 { media_type, data };
                n += 1;
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canonical::{CanonMessage, ContentPart, Role};

    #[test]
    fn embedded_ipv4_forms_follow_the_ipv4_verdict() {
        let p = |s: &str| is_public_ip(s.parse().unwrap());
        assert!(!p("64:ff9b::a9fe:a9fe"));
        assert!(p("64:ff9b::808:808"));
        assert!(!p("64:ff9b:1::1"));
        assert!(!p("2002:0a00:0001::1"));
        assert!(p("2002:0808:0808::1"));
        assert!(!p("fec0::1"));
        assert!(!p("::ffff:10.0.0.1"));
        assert!(!p("::10.0.0.1"));
        assert!(p("2606:4700::1111"));
    }

    #[tokio::test]
    async fn too_many_remote_images_rejected_before_fetching() {
        let f = ImageFetcher {
            max_images: 2,
            ..Default::default()
        };
        let img = |u: &str| ContentPart::Image {
            source: ImageSource::Url { url: u.into() },
        };
        let mut req = CanonicalRequest {
            messages: vec![CanonMessage {
                role: Role::User,
                content: vec![
                    img("data:image/png;base64,AAAA"),
                    img("http://198.51.100.1/a.png"),
                    img("http://198.51.100.1/b.png"),
                    img("http://198.51.100.1/c.png"),
                ],
            }],
            ..Default::default()
        };
        // The documentation range is refused, so the first fetch errors; with a
        // tiny cap the count check must trip before any network access.
        let f0 = ImageFetcher { max_images: 0, ..f };
        assert_eq!(
            f0.inline_images(&mut req).await,
            Err(PrefetchError::TooManyImages(0))
        );
    }
}
