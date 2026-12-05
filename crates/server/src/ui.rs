//! Embedded Web Portal assets (`web/dist`), with a minimal fallback page until
//! the React portal is built.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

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

fn respond(path: &str, bytes: std::borrow::Cow<'static, [u8]>) -> Response {
    let mut r = Response::new(Body::from(bytes.into_owned()));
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
    match Dist::get("index.html") {
        Some(index) => respond("index.html", index.data),
        None => {
            let mut r = Response::new(Body::from(FALLBACK_HTML));
            r.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/html; charset=utf-8"),
            );
            r.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            r
        }
    }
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
