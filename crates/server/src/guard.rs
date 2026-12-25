//! Browser-facing request guards (outermost layer).
//!
//! Protects `/mcp`, `/api/*`, `/acp*` and `/v1/*` against cross-site request
//! forgery and DNS rebinding:
//!
//! - **Host allowlist.** Only loopback hosts (`localhost`, `127.0.0.1`,
//!   `[::1]`, any port), the host of `server.public_url`, and
//!   `server.allowed_hosts` are served. A rebound name (`evil.example` that
//!   resolves to 127.0.0.1) gets `421 Misdirected Request`.
//! - **Origin check.** When a browser sends `Origin`, it must be same-origin
//!   with the request's (allowlisted) `Host`, equal to the `public_url`
//!   origin, or name an `allowed_hosts` entry. Everything else is `403`,
//!   including WebSocket upgrades to `/acp/ws`.
//! - **No simple requests.** `POST /mcp` and `POST /v1/mcp/sound` must be
//!   `application/json` (`415`),
//!   and every state-changing `/api/*` call must be `application/json` or carry
//!   `X-Pill-Router-CSRF`, so a `no-cors` form/`text/plain` post can never
//!   reach an admin route.
//! - **Exposed-bind refusal.** On a non-loopback bind, unless
//!   `server.allow_insecure_remote = true`, open (unauthenticated) gates are
//!   refused with `403`: `/acp` with `auth.api = none`, the admin API with
//!   `auth.portal = none` and `/mcp` with `auth.mcp = none`. `/v1` requests
//!   whose route plan includes a subscription tier are refused the same way
//!   by the data plane (see [`subscription_refusal`]).
//! - **After a hot swap.** The old process looks at the config file before
//!   each `/mcp`, `/api/*` and `/acp*` request it still gets, and answers `503`
//!   while it cannot read the rules there.

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use pill_router_core::config::{ApiAuthMode, McpAuthMode, PortalAuthMode, RouterConfig};

use crate::auth::AuthState;

pub const CSRF_HEADER: &str = "x-pill-router-csrf";

fn deny(status: StatusCode, kind: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({"error": {"type": kind, "message": message}})),
    )
        .into_response()
}

fn guarded_path(path: &str) -> bool {
    path == "/mcp"
        || path.starts_with("/mcp/")
        || path.starts_with("/api/")
        || path == "/acp"
        || path.starts_with("/acp/")
        || path.starts_with("/v1/")
}

/// The guarded paths but `/v1/*`.
fn control_path(path: &str) -> bool {
    guarded_path(path) && !path.starts_with("/v1/")
}

/// After a hot swap, the old process cannot tell which rules hold by now: the
/// next connection reaches the new one.
pub(crate) fn just_updated() -> Response {
    let mut r = deny(
        StatusCode::SERVICE_UNAVAILABLE,
        "router_updated",
        "The router was just updated. Try again.",
    );
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    r
}

fn is_acp_path(path: &str) -> bool {
    path == "/acp" || path.starts_with("/acp/")
}

/// Split `host[:port]` (IPv6 in brackets) into lowercase host and port.
pub fn split_authority(auth: &str) -> (String, Option<u16>) {
    let a = auth.trim().to_ascii_lowercase();
    if let Some(rest) = a.strip_prefix('[') {
        if let Some((h, tail)) = rest.split_once(']') {
            let port = tail.strip_prefix(':').and_then(|p| p.parse().ok());
            return (format!("[{h}]"), port);
        }
        return (a, None);
    }
    match a.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse().ok()),
        _ => (a, None),
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
        || host.ends_with(".localhost")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Parsed origin: scheme, host, effective port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

fn parse_origin(s: &str) -> Option<Origin> {
    let (scheme, rest) = s.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = split_authority(authority);
    let port = port.or_else(|| default_port(&scheme));
    Some(Origin { scheme, host, port })
}

fn public_origin(cfg: &RouterConfig) -> Option<Origin> {
    cfg.server.public_url.as_deref().and_then(parse_origin)
}

fn allowed_host_entry(cfg: &RouterConfig, host: &str, port: Option<u16>) -> bool {
    cfg.server.allowed_hosts.iter().any(|entry| {
        let (h, p) = split_authority(entry);
        h == host && (p.is_none() || p == port)
    })
}

/// Whether the `Host` header value may be served.
pub fn host_allowed(cfg: &RouterConfig, host_header: &str) -> bool {
    let (host, port) = split_authority(host_header);
    if is_loopback_host(&host) {
        return true;
    }
    if let Some(p) = public_origin(cfg)
        && p.host == host
        && (port.is_none() || port == p.port)
    {
        return true;
    }
    allowed_host_entry(cfg, &host, port)
}

/// Whether a browser `Origin` may talk to a request addressed to `host_header`.
pub fn origin_allowed(cfg: &RouterConfig, origin: &str, host_header: Option<&str>) -> bool {
    let Some(o) = parse_origin(origin) else {
        // `null`, file:, chrome-extension:, malformed: never trusted.
        return false;
    };
    if let Some(h) = host_header {
        let (hh, hp) = split_authority(h);
        let hp = hp.or_else(|| default_port(&o.scheme));
        if o.host == hh && o.port == hp && host_allowed(cfg, h) {
            return true;
        }
    }
    if let Some(p) = public_origin(cfg)
        && p == o
    {
        return true;
    }
    allowed_host_entry(cfg, &o.host, o.port)
}

fn content_type_is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| {
            let base = v.split(';').next().unwrap_or("").trim().to_string();
            base == "application/json"
                || (base.starts_with("application/") && base.ends_with("+json"))
        })
}

fn request_host(req: &Request<Body>) -> Option<String> {
    req.headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_string()))
}

/// Outermost guard layer. See the module docs.
pub async fn browser_guard(
    State(auth): State<AuthState>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if !guarded_path(&path) {
        return with_security_headers(next.run(req).await);
    }
    // `/v1` clients are mid-work: they go on, on the rules last read.
    if control_path(&path) && auth.config.follow_after_handover().is_err() {
        return just_updated();
    }
    let cfg = auth.config.current();
    let host = request_host(&req);
    if let Some(h) = host.as_deref()
        && !host_allowed(&cfg, h)
    {
        return deny(
            StatusCode::MISDIRECTED_REQUEST,
            "invalid_host",
            "this host name is not served here (DNS rebinding protection); add it to server.allowed_hosts",
        );
    }
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let ok = origin
            .to_str()
            .is_ok_and(|o| origin_allowed(&cfg, o, host.as_deref()));
        if !ok {
            return deny(
                StatusCode::FORBIDDEN,
                "cross_origin_forbidden",
                "cross-origin request refused",
            );
        }
    }
    let method = req.method().clone();
    if (path == "/mcp" || path.starts_with("/mcp/") || path == pill_router_proxy::sound::MCP_PATH)
        && method == Method::POST
        && !content_type_is_json(req.headers())
    {
        return deny(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "MCP requests must be Content-Type: application/json",
        );
    }
    if path.starts_with("/api/")
        && !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS)
        && !content_type_is_json(req.headers())
        && !req.headers().contains_key(CSRF_HEADER)
    {
        return deny(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "state-changing admin requests must be Content-Type: application/json (or send X-Pill-Router-CSRF)",
        );
    }
    if exposed_without_opt_in(&auth, &cfg) {
        if is_acp_path(&path) && cfg.auth.api == ApiAuthMode::None {
            return deny(
                StatusCode::FORBIDDEN,
                "acp_remote_refused",
                "ACP ingress grants harness-level execution; enable auth.api = \"api_keys\" (or set server.allow_insecure_remote) before exposing it on a non-loopback address",
            );
        }
        if path.starts_with("/api/")
            && path != "/api/auth/status"
            && cfg.auth.portal == PortalAuthMode::None
        {
            return deny(
                StatusCode::FORBIDDEN,
                "admin_remote_refused",
                "the admin API is open (auth.portal = none); set a portal password (or server.allow_insecure_remote) before exposing it on a non-loopback address",
            );
        }
        if (path == "/mcp" || path.starts_with("/mcp/")) && cfg.auth.mcp == McpAuthMode::None {
            return deny(
                StatusCode::FORBIDDEN,
                "mcp_remote_refused",
                "the MCP control plane is open (auth.mcp = none); enable auth.mcp = \"bearer_tokens\" (or set server.allow_insecure_remote) before exposing it on a non-loopback address",
            );
        }
    }
    with_security_headers(next.run(req).await)
}

/// Non-loopback bind without `server.allow_insecure_remote`.
fn exposed_without_opt_in(auth: &AuthState, cfg: &RouterConfig) -> bool {
    !auth.binds_loopback() && !cfg.server.allow_insecure_remote
}

/// Refusal message for `/v1` routes that reach a subscription harness while
/// the data plane is unauthenticated on an exposed bind (a harness caller can
/// read whatever files the harness can).
pub fn subscription_refusal(auth: &AuthState) -> Option<String> {
    let cfg = auth.config.current();
    (exposed_without_opt_in(auth, &cfg) && cfg.auth.api == ApiAuthMode::None).then(|| {
        "subscription (harness) routes are refused on a non-loopback address while auth.api = none; enable auth.api = \"api_keys\" (or set server.allow_insecure_remote)".to_string()
    })
}

/// Anti-framing and sniffing headers on every response.
pub fn with_security_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.entry(header::CONTENT_SECURITY_POLICY)
        .or_insert(HeaderValue::from_static("frame-ancestors 'none'"));
    h.entry(header::X_FRAME_OPTIONS)
        .or_insert(HeaderValue::from_static("DENY"));
    h.entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert(HeaderValue::from_static("nosniff"));
    h.entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    r
}

/// Startup warnings for exposed binds with open gates.
pub fn exposure_warnings(cfg: &RouterConfig, bind: &str) -> Vec<String> {
    if pill_router_core::config::is_loopback_bind(bind) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if cfg.auth.api == ApiAuthMode::None {
        if cfg.server.allow_insecure_remote {
            out.push(format!(
                "SECURITY: listening on non-loopback {bind} with auth.api = none and allow_insecure_remote = true; anyone who can reach this port can run prompts and ACP harness tools as your accounts"
            ));
        } else {
            out.push(format!(
                "SECURITY: listening on non-loopback {bind} with auth.api = none; /v1 API-provider routes are open to the network, while /acp and /v1 subscription routes are refused until API keys are enabled"
            ));
        }
    }
    let open = if cfg.server.allow_insecure_remote {
        "open to the network"
    } else {
        "refused until auth is enabled"
    };
    if cfg.auth.portal == PortalAuthMode::None {
        out.push(format!(
            "SECURITY: listening on non-loopback {bind} with portal auth off; the admin API is {open}"
        ));
    }
    if cfg.auth.mcp == McpAuthMode::None {
        out.push(format!(
            "SECURITY: listening on non-loopback {bind} with MCP auth off; control-plane tools are {open}"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(public: Option<&str>, extra: &[&str]) -> RouterConfig {
        let mut c = RouterConfig::default();
        c.server.public_url = public.map(str::to_string);
        c.server.allowed_hosts = extra.iter().map(|s| s.to_string()).collect();
        c
    }

    #[test]
    fn hosts() {
        let c = cfg(Some("https://router.example.com"), &["box.lan:8317"]);
        for ok in [
            "localhost",
            "localhost:8317",
            "127.0.0.1:1",
            "[::1]:8317",
            "router.example.com",
            "router.example.com:443",
            "box.lan:8317",
        ] {
            assert!(host_allowed(&c, ok), "{ok}");
        }
        for bad in [
            "evil.example",
            "evil.example:8317",
            "router.example.com:8443",
            "box.lan:9999",
            "127.0.0.1.evil.example",
        ] {
            assert!(!host_allowed(&c, bad), "{bad}");
        }
    }

    #[test]
    fn origins() {
        let c = cfg(Some("https://router.example.com"), &[]);
        let h = Some("127.0.0.1:8317");
        assert!(origin_allowed(&c, "http://127.0.0.1:8317", h));
        assert!(!origin_allowed(&c, "http://127.0.0.1:3000", h));
        assert!(!origin_allowed(&c, "http://localhost:8317", h));
        assert!(!origin_allowed(&c, "https://evil.example", h));
        assert!(!origin_allowed(&c, "null", h));
        assert!(origin_allowed(&c, "https://router.example.com", h));
        // public_url pins the scheme.
        assert!(!origin_allowed(&c, "http://router.example.com", h));
        assert!(origin_allowed(
            &c,
            "https://router.example.com",
            Some("router.example.com")
        ));
    }

    #[test]
    fn content_types() {
        let mut h = HeaderMap::new();
        assert!(!content_type_is_json(&h));
        h.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        assert!(!content_type_is_json(&h));
        h.insert(
            header::CONTENT_TYPE,
            "application/json; charset=utf-8".parse().unwrap(),
        );
        assert!(content_type_is_json(&h));
    }

    #[test]
    fn warnings_only_for_exposed_binds() {
        let c = RouterConfig::default();
        assert!(exposure_warnings(&c, "127.0.0.1:8317").is_empty());
        assert_eq!(exposure_warnings(&c, "0.0.0.0:8317").len(), 3);
    }
}
