//! `pill-router healthcheck`: probe a running router's `/healthz`.
//!
//! Used as the container `HEALTHCHECK`, so the image needs no `curl`.

use std::time::Duration;

/// Default probe timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

/// Derive the local `/healthz` URL from a `host:port` bind. Wildcard binds
/// (`0.0.0.0`, `[::]`) are probed on loopback (`127.0.0.1`, `[::1]`).
pub fn url_for_bind(bind: &str) -> anyhow::Result<String> {
    let bind = bind.trim();
    let (host, port) = if let Some(rest) = bind.strip_prefix('[') {
        let (h, tail) = rest
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("invalid bind address {bind:?}"))?;
        let port = tail
            .strip_prefix(':')
            .ok_or_else(|| anyhow::anyhow!("bind address {bind:?} has no port"))?;
        (format!("[{h}]"), port)
    } else {
        let (h, port) = bind
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("bind address {bind:?} has no port"))?;
        if h.contains(':') {
            // Unbracketed IPv6 such as `:::8317`.
            (format!("[{h}]"), port)
        } else {
            (h.to_string(), port)
        }
    };
    let port: u16 = port
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid port in bind address {bind:?}"))?;
    let host = match host.as_str() {
        "" | "0.0.0.0" => "127.0.0.1".to_string(),
        "[::]" | "[0:0:0:0:0:0:0:0]" => "[::1]".to_string(),
        _ => host,
    };
    Ok(format!("http://{host}:{port}/healthz"))
}

/// GET `url`; succeed only on HTTP 200. Ignores proxy environment variables
/// and does not follow redirects.
pub async fn check(url: &str, timeout: Duration) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|e| anyhow::anyhow!("building HTTP client: {e}"))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("{url}: {e}"))?;
    let status = resp.status();
    if status == reqwest::StatusCode::OK {
        Ok(())
    } else {
        anyhow::bail!("{url}: HTTP {}", status.as_u16())
    }
}
