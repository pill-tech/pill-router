//! Embedded Web Portal assets (`web/dist`), with a minimal fallback page until
//! the React portal is built.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use rust_embed::RustEmbed;
use sha2::{Digest, Sha256};

#[derive(RustEmbed)]
#[folder = "../../web/dist"]
#[allow_missing = true]
struct Dist;

const FALLBACK_HTML: &str = include_str!("fallback.html");

fn content_type(path: &str) -> std::borrow::Cow<'static, str> {
    match path.rsplit('.').next() {
        Some("webmanifest") => "application/manifest+json; charset=utf-8".into(),
        Some("js" | "mjs") => "application/javascript; charset=utf-8".into(),
        Some("html") => "text/html; charset=utf-8".into(),
        Some("css") => "text/css; charset=utf-8".into(),
        Some("svg") => "image/svg+xml".into(),
        _ => mime_guess::from_path(path)
            .first_or_octet_stream()
            .essence_str()
            .to_owned()
            .into(),
    }
}

fn cache_control(path: &str) -> &'static str {
    if path == "sw.js" {
        // Browsers must always see the newest worker, or an update can never land.
        "no-cache, no-store, must-revalidate"
    } else if path.starts_with("assets/") {
        // Hashed names: a new build gets a new URL.
        "public, max-age=31536000, immutable"
    } else {
        // Fonts, icons and the shell keep their names across builds, so they revalidate.
        "no-cache"
    }
}

/// `'sha256-…'` sources for the inline `<tag>` elements of `html` (those
/// without a `src`), each with a leading space.
fn inline_sources(html: &str, tag: &str) -> String {
    // Browsers hash the text after newline normalization.
    let html = html.replace("\r\n", "\n");
    let (open, close) = (format!("<{tag}"), format!("</{tag}>"));
    let mut out = String::new();
    let mut rest = html.as_str();
    while let Some(at) = rest.find(&open) {
        rest = &rest[at + open.len()..];
        let Some((attrs, after)) = rest.split_once('>') else {
            break;
        };
        let Some((text, after)) = after.split_once(&close) else {
            break;
        };
        if !attrs.contains("src=") {
            let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(text));
            out.push_str(&format!(" 'sha256-{hash}'"));
        }
        rest = after;
    }
    out
}

/// The content security policy of a portal page: everything from this origin
/// only, plus the inline scripts and styles `html` itself holds. Built from
/// the bytes served, so the hashes always match them.
fn page_policy(html: &[u8]) -> String {
    let html = String::from_utf8_lossy(html);
    format!(
        "default-src 'self'; script-src 'self'{}; style-src 'self'{}; img-src 'self'; \
         font-src 'self'; connect-src 'self'; worker-src 'self'; manifest-src 'self'; \
         object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        inline_sources(&html, "script"),
        inline_sources(&html, "style"),
    )
}

fn respond(path: &str, bytes: std::borrow::Cow<'static, [u8]>) -> Response {
    let policy = path
        .ends_with(".html")
        .then(|| HeaderValue::from_str(&page_policy(&bytes)).ok())
        .flatten();
    let mut r = Response::new(Body::from(bytes.into_owned()));
    if let Some(v) = policy {
        r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, v);
    }
    if let Ok(v) = HeaderValue::from_str(&content_type(path)) {
        r.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control(path)),
    );
    r.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    if path == "sw.js" {
        r.headers_mut()
            .insert("service-worker-allowed", HeaderValue::from_static("/"));
    }
    r
}

/// Whether a built portal is embedded.
pub fn portal_built() -> bool {
    Dist::get("index.html").is_some()
}

/// Static file handler with SPA fallback to `index.html`.
pub async fn static_handler(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    if path.contains("..") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if let Some(file) = Dist::get(path) {
        return respond(path, file.data);
    }
    // Unknown asset paths 404; everything else is a client route.
    let looks_like_asset = path.rsplit('/').next().is_some_and(|f| f.contains('.'));
    if looks_like_asset && path != "index.html" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let page = Dist::get("index.html").map_or(FALLBACK_HTML.as_bytes().into(), |f| f.data);
    respond("index.html", page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header<'a>(r: &'a Response, name: &str) -> Option<&'a str> {
        r.headers().get(name).and_then(|v| v.to_str().ok())
    }

    fn served(path: &str) -> Response {
        respond(path, std::borrow::Cow::Borrowed(b"x"))
    }

    #[test]
    fn manifest_is_served_as_a_web_manifest() {
        let r = served("manifest.webmanifest");
        assert_eq!(
            header(&r, "content-type"),
            Some("application/manifest+json; charset=utf-8")
        );
        assert_eq!(header(&r, "cache-control"), Some("no-cache"));
        assert_eq!(header(&r, "service-worker-allowed"), None);
    }

    #[test]
    fn service_worker_is_never_cached_and_may_control_the_whole_origin() {
        let r = served("sw.js");
        assert_eq!(
            header(&r, "content-type"),
            Some("application/javascript; charset=utf-8")
        );
        assert_eq!(
            header(&r, "cache-control"),
            Some("no-cache, no-store, must-revalidate")
        );
        assert_eq!(header(&r, "service-worker-allowed"), Some("/"));
        assert_eq!(header(&r, "x-content-type-options"), Some("nosniff"));
    }

    fn policy(r: &Response) -> &str {
        header(r, "content-security-policy").unwrap_or_default()
    }

    #[test]
    fn page_policy_allows_only_the_inline_blocks_of_the_page() {
        // The hash of `alert('Hello, world.');` in the CSP specification.
        let hash = "'sha256-qznLcsROx4GACP2dm0UCKCzCG+HiZ1guq6ZZDob/Tng='";
        let page = "<script>alert('Hello, world.');</script>\
             <script type=\"module\" src=\"/assets/a.js\"></script><style>a{}</style>";
        let got = page_policy(page.as_bytes());
        assert!(
            got.contains(&format!("; script-src 'self' {hash}; ")),
            "{got}"
        );
        assert_eq!(got.matches("'sha256-").count(), 2, "{got}");
        assert!(got.contains("; style-src 'self' 'sha256-"), "{got}");
        for want in [
            "default-src 'self'",
            "object-src 'none'",
            "base-uri 'none'",
            "form-action 'self'",
            "frame-ancestors 'none'",
        ] {
            assert!(got.split("; ").any(|d| d == want), "{want}: {got}");
        }
        assert!(!got.contains("unsafe"), "{got}");
        // Line endings do not change what the browser hashes.
        assert_eq!(
            inline_sources("<script>a\r\nb</script>", "script"),
            inline_sources("<script>a\nb</script>", "script")
        );
        let plain = page_policy(b"<p>no inline blocks</p>");
        assert!(plain.contains("script-src 'self'; style-src 'self'; "));
    }

    /// Counts and hashes the inline blocks its own way (backwards from each
    /// closing tag), so a page edit [`inline_sources`] misreads fails here.
    #[test]
    fn every_inline_block_of_the_embedded_pages_is_in_their_policy() {
        let mut pages = vec![("fallback.html".to_string(), FALLBACK_HTML.as_bytes().into())];
        for name in Dist::iter().filter(|n| n.ends_with(".html")) {
            pages.push((name.to_string(), Dist::get(&name).unwrap().data));
        }
        for (name, bytes) in pages {
            let r = respond(&name, bytes.clone());
            let page = String::from_utf8(bytes.into_owned()).unwrap();
            let lower = page.to_ascii_lowercase();
            let mut found = 0;
            for (tag, directive) in [("script", "script-src "), ("style", "style-src ")] {
                let sources = policy(&r)
                    .split("; ")
                    .find(|d| d.starts_with(directive))
                    .unwrap();
                let mut inline = 0;
                for (close, _) in lower.match_indices(&format!("</{tag}")) {
                    let open = lower[..close].rfind(&format!("<{tag}")).unwrap();
                    let end = open + lower[open..close].find('>').unwrap();
                    let attrs = &lower[open..end];
                    // An odd quote: the `>` found was inside an attribute.
                    assert_eq!(attrs.matches('"').count() % 2, 0, "{name}: {attrs}");
                    if attrs.split_whitespace().any(|a| a.starts_with("src=")) {
                        continue;
                    }
                    inline += 1;
                    let digest = Sha256::digest(&page.as_bytes()[end + 1..close]);
                    let hash = base64::engine::general_purpose::STANDARD.encode(digest);
                    assert!(
                        sources.contains(&format!("'sha256-{hash}'")),
                        "{name}: {attrs}"
                    );
                }
                assert_eq!(sources.matches("'sha256-").count(), inline, "{name}: {tag}");
                found += inline;
            }
            assert!(found > 0, "{name}: no inline block found");
        }
    }

    #[test]
    fn only_pages_carry_the_page_policy() {
        assert!(policy(&served("index.html")).starts_with("default-src 'self'"));
        for path in ["sw.js", "assets/a.js", "assets/a.css", "favicon.svg"] {
            assert_eq!(policy(&served(path)), "", "{path}");
        }
    }

    #[test]
    fn hashed_assets_are_immutable() {
        for (path, mime) in [
            (
                "assets/index-abc123.js",
                "application/javascript; charset=utf-8",
            ),
            ("assets/index-abc123.css", "text/css; charset=utf-8"),
        ] {
            let r = served(path);
            assert_eq!(header(&r, "content-type"), Some(mime), "{path}");
            assert_eq!(
                header(&r, "cache-control"),
                Some("public, max-age=31536000, immutable"),
                "{path}"
            );
            assert_eq!(header(&r, "service-worker-allowed"), None, "{path}");
        }
    }

    #[test]
    fn icons_and_the_shell_revalidate() {
        for (path, mime) in [
            ("index.html", "text/html; charset=utf-8"),
            ("icon-512.png", "image/png"),
            ("favicon.svg", "image/svg+xml"),
            ("fonts/InstrumentSans-latin.woff2", "font/woff2"),
        ] {
            let r = served(path);
            assert_eq!(header(&r, "content-type"), Some(mime), "{path}");
            assert_eq!(header(&r, "cache-control"), Some("no-cache"), "{path}");
        }
    }

    #[tokio::test]
    async fn client_routes_fall_back_to_the_html_shell() {
        for route in ["/", "/resets", "/accounts", "/access"] {
            let r = static_handler(route.parse().unwrap()).await;
            assert_eq!(r.status(), StatusCode::OK, "{route}");
            assert_eq!(
                header(&r, "content-type"),
                Some("text/html; charset=utf-8"),
                "{route}"
            );
            assert_eq!(header(&r, "cache-control"), Some("no-cache"), "{route}");
            // The policy is the one of the very page sent, inline blocks included.
            let policy = policy(&r).to_string();
            let page = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(policy, page_policy(&page), "{route}");
            let page = String::from_utf8(page.to_vec()).unwrap();
            for tag in ["script", "style"] {
                for source in inline_sources(&page, tag).split_whitespace() {
                    assert!(policy.contains(source), "{route}: {source}");
                }
            }
            // The built page's theme script, or the fallback page's styles.
            assert!(policy.contains("'sha256-"), "{route}: {policy}");
        }
    }

    #[tokio::test]
    async fn handler_404s_missing_scripts_and_serves_routes_as_html() {
        let r = static_handler("/assets/index-missing.js".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(header(&r, "cache-control"), None);
        let r = static_handler("/missing.js".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = static_handler("/routes?demo=1".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(header(&r, "content-type"), Some("text/html; charset=utf-8"));
    }

    /// Runs against the embedded portal when `web/dist` was built before the crate.
    #[tokio::test]
    async fn handler_serves_the_worker_and_manifest_with_their_headers() {
        if !portal_built() {
            return;
        }
        let r = static_handler("/sw.js".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            header(&r, "content-type"),
            Some("application/javascript; charset=utf-8")
        );
        assert_eq!(
            header(&r, "cache-control"),
            Some("no-cache, no-store, must-revalidate")
        );
        assert_eq!(header(&r, "service-worker-allowed"), Some("/"));
        assert_eq!(header(&r, "x-content-type-options"), Some("nosniff"));

        let r = static_handler("/manifest.webmanifest".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            header(&r, "content-type"),
            Some("application/manifest+json; charset=utf-8")
        );
        assert_eq!(header(&r, "cache-control"), Some("no-cache"));
        assert_eq!(header(&r, "service-worker-allowed"), None);

        let r = static_handler("/fonts/InstrumentSans-latin.woff2".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(header(&r, "cache-control"), Some("no-cache"));
    }

    #[tokio::test]
    async fn unknown_files_404_and_traversal_is_refused() {
        let r = static_handler("/assets/missing-0000.js".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        let r = static_handler("/../secret".parse().unwrap()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
}
