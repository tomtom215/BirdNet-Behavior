//! Axum server setup and lifecycle.
//!
//! Configures the axum Router with Tower middleware (`CORS`, tracing,
//! rate limiting, a stateless CSRF guard, and response-hardening security
//! headers), mounts API routes, and manages graceful shutdown.

use axum::Router;
use axum::http::{HeaderValue, Method, header};
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::rate_limit::{RateLimitConfig, RateLimiter};
use crate::routes;
use crate::state::AppState;

/// Server configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Listen address (default: 127.0.0.1:8502).
    pub addr: SocketAddr,
    /// Path to the `SQLite` database.
    pub db_path: PathBuf,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            addr: SocketAddr::from(([127, 0, 0, 1], 8502)),
            db_path: PathBuf::from("birds.db"),
        }
    }
}

/// Server errors.
#[derive(Debug)]
pub enum ServerError {
    /// Failed to bind to address.
    Bind(String),
    /// Server runtime error.
    Runtime(String),
    /// Database initialization error.
    Database(String),
}

impl fmt::Display for ServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bind(msg) => write!(f, "bind error: {msg}"),
            Self::Runtime(msg) => write!(f, "runtime error: {msg}"),
            Self::Database(msg) => write!(f, "database error: {msg}"),
        }
    }
}

impl std::error::Error for ServerError {}

/// The span every request is traced under: its method and the route it
/// matched, by template.
///
/// `TraceLayer`'s default span records the full URI, so a station logging at
/// `debug` wrote every live share link (`/r/{token}`, where the token *is*
/// the access) into its journal — and from there into the support bundle that
/// operators attach to public bug reports. The template names the route
/// without the token. A request that matched no route has no template, and is
/// recorded by its path; the query string is left out of both, because the
/// route says what a request was and the query is the caller's data.
fn request_span<B>(req: &axum::http::Request<B>) -> tracing::Span {
    let path = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or_else(|| req.uri().path(), axum::extract::MatchedPath::as_str);
    tracing::debug_span!(
        "request",
        method = %req.method(),
        route = %path,
        version = ?req.version(),
    )
}

/// Build the axum application router with all middleware and routes,
/// gating `/admin/*` behind the v2 cookie-session middleware.
///
/// Applies a per-IP token-bucket rate limiter (30 req/s, burst 60) to
/// protect the API from overload.  Static assets and WebSocket connections
/// share the same limit bucket as API calls but are lightweight by nature.
///
/// Admin authentication is cookie-based (the O-14/O-15 wire flip):
/// `CADDY_USER`/`CADDY_PWD` feed the cookie middleware via the env (the
/// bootstrap in `helpers::auth` hashes them into the seed admin row's
/// `pwd_argon2`), and the middleware open-bypasses when no admin password
/// is configured — matching the fresh-Pi "no password = open admin" contract.
pub fn build_router(state: AppState) -> Router {
    // Rate limiter: 30 req/s sustained, 60-request burst per IP, keyed on the
    // client address that `BIRDNET_TRUSTED_PROXIES` resolves.
    build_router_with_rate_limit(
        state,
        RateLimitConfig {
            trusted_proxies: trusted_proxies_from_env(),
            ..RateLimitConfig::default()
        },
    )
}

/// Read the trusted-proxy list from `BIRDNET_TRUSTED_PROXIES`.
///
/// Unset falls back to [`crate::client_ip::TrustedProxies::default`] (loopback plus the private
/// ranges). A value that does not parse is **not** silently ignored: it logs
/// the offending entry and falls back to loopback only, which is the safe
/// direction — a station whose trust list did not load records real peer
/// addresses and rate-limits each separately, rather than believing headers on
/// the strength of a list that failed to build.
fn trusted_proxies_from_env() -> crate::client_ip::TrustedProxies {
    let Ok(spec) = std::env::var("BIRDNET_TRUSTED_PROXIES") else {
        return crate::client_ip::TrustedProxies::default();
    };
    match crate::client_ip::TrustedProxies::parse(&spec) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(
                error = %e,
                "BIRDNET_TRUSTED_PROXIES did not parse; trusting loopback only.                  Forwarded client-IP headers from any other peer will be ignored."
            );
            crate::client_ip::TrustedProxies::loopback_only()
        }
    }
}

/// Build the router with an explicit rate-limit configuration.
///
/// [`build_router`] uses the shipped default and is what the station runs. This
/// variant exists for the visual-QA fixture (`examples/screenshot_server`),
/// which is deliberately hammered by a machine-speed harness: the sweep loads
/// 152 pages back to back, far above any rate a browser produces. Throttling
/// the harness that exists to hammer this server tests nothing about the
/// product, and turns an unlucky burst into a red build on an asset `429`.
///
/// Measured for contrast, so the default is not adjusted on a hunch: a cold
/// dashboard load is 24 requests, the heaviest page (recordings) 34, and two
/// rapid dashboard loads back to back 48 — all comfortably inside the 60-burst
/// default, with no `429`. Real clients are nowhere near the limit, so the
/// production numbers stay exactly as they were.
pub fn build_router_with_rate_limit(state: AppState, rate_limit: RateLimitConfig) -> Router {
    build_router_with(state, rate_limit, build_cors_layer())
}

/// [`build_router_with_rate_limit`] with the CORS policy given, rather than read
/// from the environment: the environment is process-wide, so a test cannot set
/// `BIRDNET_CORS_ALLOWED_ORIGINS` without every other test in the binary seeing it.
fn build_router_with(state: AppState, rate_limit: RateLimitConfig, cors: CorsLayer) -> Router {
    // Read once, here, for the same reason `trusted_proxies_from_env` is read
    // here: every entry point that builds a router — the daemon, `start`, the
    // screenshot fixture, the test harnesses — then agrees on the prefix
    // without each remembering to install it. `init` is idempotent, so a
    // process that builds several routers keeps the first answer.
    crate::base_path::init(crate::base_path::from_env());

    let limiter = Arc::new(RateLimiter::new(rate_limit));

    // Gate `/admin/*` behind the v2 cookie middleware. The middleware
    // handles the "no admin password configured" bypass internally
    // (matches the pre-flip basic-auth contract).
    // `/admin` *and* every state-changing page route go behind the same gate.
    // The page routes were public until it was noticed that they let anyone who
    // could load the dashboard delete a detection, rewrite a review verdict or
    // change the station's configuration — none of which is "viewing". The
    // middleware still bypasses entirely when no admin password is configured,
    // so a fresh station is unaffected.
    let admin = routes::admin_routes().merge(routes::pages::mutating_router());
    let admin = crate::auth_middleware::apply(admin, state.clone());

    // O-1: the mutating `/api/v2` endpoints. A separate router, because
    // `public_routes()` is asserted read-only by
    // `tests/public_router_is_read_only.rs` and these are mutating; and
    // because they authenticate with a bearer token rather than a cookie, so
    // they must not inherit the admin middleware's open-when-no-password
    // bypass. On a station with no `BNB_API_TOKEN` every one of them is 404.
    let api_write = crate::api_token::require_bearer(routes::api_write::router(), state.clone());

    // O-4: on a private station the public router sits behind the same
    // session gate, with the carve-outs `private_mode::is_open` names. On an
    // open station the layer passes everything through untouched.
    let public = crate::auth_middleware::apply_public(routes::public_routes(), state.clone());

    let request_metrics = state.metrics();
    let headers_state = state.clone();
    let router = public.merge(admin).merge(api_write).with_state(state);

    // Layer order is outermost-last. The CSRF guard runs after rate limiting
    // (so request floods are still throttled) and before auth, rejecting
    // cross-site state-changing requests. The security-headers layer is added
    // last so it decorates *every* response — 401/404/429, static files, and
    // handler output alike.
    let router = router
        .layer(axum::middleware::from_fn(
            crate::security::csrf_guard_middleware,
        ))
        .layer(axum::middleware::from_fn(move |req, next| {
            let limiter = Arc::clone(&limiter);
            crate::rate_limit::rate_limit_middleware(limiter, req, next)
        }))
        .layer(TraceLayer::new_for_http().make_span_with(request_span))
        .layer(cors)
        .layer(axum::middleware::from_fn_with_state(
            headers_state,
            crate::security::security_headers_middleware,
        ))
        // Outside everything else so it measures what the client actually
        // experienced — compression and header rewriting included — rather
        // than the handler in isolation.
        .layer(axum::middleware::from_fn(move |req, next| {
            let metrics = Arc::clone(&request_metrics);
            crate::metrics::http_metrics_middleware(metrics, req, next)
        }))
        // Outermost, and it has to be: `security_headers_middleware` buffers
        // every `text/html` body and runs `String::from_utf8_lossy` over it to
        // stamp CSP nonces. Placed *inside* that layer, this one handed it a
        // gzip stream still labelled `text/html`, and every byte above 0x7F —
        // starting with gzip's own `0x8b` magic — came back as U+FFFD. The
        // wire bytes looked plausible (`1f ef bf bd 08 …`, right length,
        // correct `Content-Encoding`) and no browser could decode a single
        // page. Compression must see the finished body, so it goes last.
        .layer(CompressionLayer::new().compress_when(should_compress));

    mount(router)
}

/// Mount the finished router under the configured base path.
///
/// `Router::nest` and not a manual prefix strip: nesting rewrites the path
/// axum matches on, so every route, extractor and `nest("/api/v2", …)` inside
/// keeps working with the paths it was written with. Nothing below this line
/// knows the prefix exists.
///
/// # The two routes beside the nest
///
/// Both were found by probing axum 0.8.9 rather than assumed, and each is a
/// URL a real visitor produces:
///
/// * **`/`** — the host root. Without this an operator who visits
///   `https://home.example/` gets a bare 404 from the station, which reads as
///   "the station is down" rather than "you want the /birdnet path".
/// * **`{base}/`** — the prefix *with* a trailing slash. `nest("/b", …)`
///   matches `/b` and `/b/x` but **not** `/b/` — measured, in the version this
///   workspace pins. That is the URL a browser shows after any link to the
///   root, and the one most proxies forward, so without this route the feature
///   fails on the first page an operator opens.
///
/// The trailing-slash route redirects rather than serving, so there is one
/// canonical URL for the station root instead of two that a cache and a
/// relative link would treat differently.
fn mount(router: Router) -> Router {
    let base = crate::base_path::current();
    if base.is_empty() {
        return router;
    }
    let target = base.as_str().to_owned();
    tracing::info!(base_path = %target, "serving under a reverse-proxy base path");
    let to_root = move || {
        let target = target.clone();
        async move { axum::response::Redirect::temporary(&target) }
    };
    Router::new()
        .route("/", axum::routing::get(to_root.clone()))
        .route(&format!("{}/", base.as_str()), axum::routing::get(to_root))
        .nest(base.as_str(), router)
}

/// Content types worth compressing, as prefixes matched against `Content-Type`.
///
/// An **allow**-list, not a deny-list, and deliberately so — see
/// [`should_compress`].
const COMPRESSIBLE_PREFIXES: &[&str] = &[
    "text/", // html, css, plain, calendar (the .ics feeds)
    // — but NOT text/event-stream; see the explicit refusal in should_compress.
    "application/json",          // the whole v2 API
    "application/javascript",    // htmx and the four small scripts
    "application/xml",           // OpenAPI, sitemap-shaped things
    "application/rss+xml",       // /feeds/*.rss
    "application/atom+xml",      //
    "application/manifest+json", // the PWA manifest
    "image/svg+xml",             // every chart this app draws
    "font/",                     // the self-hosted webfonts (woff2 is already
                                 // compressed and gains nothing, but the predicate below only *permits*
                                 // compression — gzip on an incompressible body costs a few ms once, and the
                                 // browser caches it immutably).
];

/// Whether a response should be gzipped.
///
/// `tower_http`'s `DefaultPredicate` is a deny-list: everything above 32 bytes
/// that is not gRPC, not `image/*` and not `text/event-stream`. That is the
/// wrong shape for this server, for one reason that matters and one that does:
///
/// * **Range requests.** `/api/v2/recordings/{file}` serves audio with
///   `206 Partial Content` and a `Content-Range` computed from the file. A
///   compressing layer rewrites the body but not that header, so the response
///   describes a byte range it no longer contains and the `<audio>` element
///   gets a corrupt clip. `DefaultPredicate` does not exclude 206, and
///   `audio/wav` is not `image/*`.
/// * **Bodies that are already compressed.** Spectrogram PNGs (now genuinely
///   deflated), the `.tar.gz` backup download, WAV audio. Gzipping those burns
///   Pi CPU to add bytes.
///
/// So this permits only what is known to be text-shaped, and anything new is
/// uncompressed until someone adds it here. `text/event-stream` — the log
/// stream — is not in the list, which is what keeps SSE unbuffered.
///
/// A response that already carries `Content-Encoding` is left alone: the layer
/// itself checks that, but stating it here is cheaper than re-deriving it.
///
/// Public so `tests/responses_are_compressed.rs` can assert the policy directly
/// rather than by inferring it from whichever routes happen to be reachable in
/// a fixture — the negative cases (audio, PNG, SSE, ranged) are the ones worth
/// pinning, and several of them need a file on disk to reach over the wire.
#[must_use]
pub fn should_compress(
    status: axum::http::StatusCode,
    _version: axum::http::Version,
    headers: &axum::http::HeaderMap,
    _extensions: &axum::http::Extensions,
) -> bool {
    use axum::http::{StatusCode, header};

    // 206 carries a Content-Range that compression would falsify.
    if status == StatusCode::PARTIAL_CONTENT || headers.contains_key(header::CONTENT_RANGE) {
        return false;
    }

    let Some(ctype) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let ctype = ctype.trim().to_ascii_lowercase();

    // `text/event-stream` is inside the `text/` prefix and must not be: the
    // live log viewer is an SSE stream, and a compressor buffers to fill its
    // window, so every line would arrive in a clump instead of when it
    // happened. Refused before the prefix scan rather than by shortening the
    // prefix, because `text/` is the right rule for everything else under it.
    if ctype.starts_with("text/event-stream") {
        return false;
    }

    COMPRESSIBLE_PREFIXES.iter().any(|p| ctype.starts_with(p))
}

/// Build the CORS policy from `BIRDNET_CORS_ALLOWED_ORIGINS`.
///
/// Secure by default: a station's own web UI is served from the same origin it
/// calls, so no cross-origin access is needed. Echoing the previous
/// `Access-Control-Allow-Origin: *` let *any* website the operator's browser
/// visited read this station's API over the LAN — so the default now allows
/// **no** cross-origin reads. Set `BIRDNET_CORS_ALLOWED_ORIGINS` (a
/// comma-separated origin list, e.g. `https://dash.example.com`) only when
/// fronting the API from a different origin.
fn build_cors_layer() -> CorsLayer {
    cors_layer_for(
        std::env::var("BIRDNET_CORS_ALLOWED_ORIGINS")
            .ok()
            .as_deref(),
    )
}

/// The CORS policy for a `BIRDNET_CORS_ALLOWED_ORIGINS` value.
///
/// # `*` is refused, not passed on
///
/// `tower-http` panics when a wildcard reaches `AllowOrigin::list`, and this
/// workspace builds with `panic = "abort"`: `BIRDNET_CORS_ALLOWED_ORIGINS=*`
/// took the process down while the router was being built, so the service
/// restarted, panicked and restarted, with the reason in a log line nobody
/// reads between two restarts. A wildcard is also exactly what the paragraph
/// above removed — any website could read the station's API over the LAN — so
/// it is not quietly turned into `AllowOrigin::any()` either. The entry is
/// dropped with an `error`; the other entries, if any, are kept; and with
/// nothing left the policy is the default (same-origin only).
///
/// An entry that is not a valid header value is dropped with a `warn` for the
/// same reason: a typo that quietly allows less than was asked for should at
/// least be in the log.
fn cors_layer_for(raw: Option<&str>) -> CorsLayer {
    let cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]);

    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        // No configured origins → same-origin only (no ACAO header emitted).
        return cors;
    };
    let mut origins: Vec<HeaderValue> = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        if entry == "*" {
            tracing::error!(
                "BIRDNET_CORS_ALLOWED_ORIGINS contains `*`, which is not supported: it would let \
                 any website read this station's API. Ignoring that entry; list the origins \
                 you mean, e.g. https://dash.example.com"
            );
            continue;
        }
        match entry.parse::<HeaderValue>() {
            Ok(origin) => origins.push(origin),
            Err(_) => {
                tracing::warn!(
                    entry,
                    "BIRDNET_CORS_ALLOWED_ORIGINS: ignoring an invalid origin"
                );
            }
        }
    }
    if origins.is_empty() {
        return cors;
    }
    tracing::info!(
        count = origins.len(),
        "CORS: allowing configured cross-origin origins"
    );
    cors.allow_origin(origins)
}

/// Start the web server.
///
/// # Errors
///
/// Returns `ServerError` if the server fails to bind or start.
pub async fn start(config: ServerConfig) -> Result<(), ServerError> {
    let state = AppState::new(config.db_path).map_err(|e| ServerError::Database(e.to_string()))?;
    let app = build_router(state);

    tracing::info!(addr = %config.addr, "starting web server");

    let listener = tokio::net::TcpListener::bind(config.addr)
        .await
        .map_err(|e| ServerError::Bind(e.to_string()))?;

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .map_err(|e| ServerError::Runtime(e.to_string()))?;

    tracing::info!("web server stopped");
    Ok(())
}

/// Wait for a shutdown signal (SIGTERM or SIGINT).
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => tracing::info!("received Ctrl+C"),
        () = terminate => tracing::info!("received SIGTERM"),
    }
}

#[cfg(test)]
mod tests {
    use super::{build_router, build_router_with_rate_limit};
    use crate::state::AppState;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt as _;

    fn test_state() -> AppState {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory");
        birdnet_db::migration::migrate(&conn).expect("migrate schema");
        AppState::from_connection(conn, std::path::PathBuf::from(":memory:"))
    }

    async fn burst_hits_429(app: axum::Router, requests: usize) -> bool {
        for _ in 0..requests {
            let req = Request::builder()
                .uri("/static/css/app.css")
                .body(Body::empty())
                .expect("request");
            let resp = app.clone().oneshot(req).await.expect("response");
            if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                return true;
            }
        }
        false
    }

    /// The shipped router must keep the strict limiter.
    ///
    /// `build_router_with_rate_limit` exists so the visual-QA fixture can opt
    /// out of throttling, which makes it newly possible to hand the *station* a
    /// permissive config and have nothing notice. The limiter's own tests cover
    /// the token bucket; this covers the wiring, which is the part that would
    /// silently regress.
    #[tokio::test]
    async fn the_shipped_router_still_rate_limits() {
        assert!(
            burst_hits_429(build_router(test_state()), 400).await,
            "build_router must apply the default limiter (30 req/s, 60 burst)"
        );
    }

    /// Ask the whole router for a page from a given `Origin`; returns the status
    /// and the `Access-Control-Allow-Origin` it answered with.
    async fn acao(app: &axum::Router, origin: &str) -> (StatusCode, Option<String>) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/static/css/app.css")
                    .header("origin", origin)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        let allowed = resp
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        (resp.status(), allowed)
    }

    fn router_with_cors(raw: Option<&str>) -> axum::Router {
        super::build_router_with(
            test_state(),
            crate::rate_limit::RateLimitConfig::default(),
            super::cors_layer_for(raw),
        )
    }

    /// `BIRDNET_CORS_ALLOWED_ORIGINS=*` used to abort the process while the router
    /// was built (`tower-http` panics on a wildcard in `AllowOrigin::list`, and the
    /// workspace builds with `panic = "abort"`). Now the router boots, serves, and
    /// allows no cross-origin read for the wildcard.
    #[tokio::test]
    async fn a_wildcard_origin_does_not_take_the_router_down() {
        for raw in ["*", " * ", "*,*", "\t*\n"] {
            let app = router_with_cors(Some(raw));
            let (status, allowed) = acao(&app, "https://evil.example").await;
            assert_eq!(status, StatusCode::OK, "{raw:?}");
            assert_eq!(
                allowed, None,
                "{raw:?}: a wildcard must not turn into permission for every website"
            );
        }
    }

    /// The counterparts: the listed origins are still allowed — and only they —
    /// including when a wildcard sits among them, and with nothing configured
    /// nobody is.
    #[tokio::test]
    async fn the_listed_origins_are_still_the_ones_allowed() {
        let listed = "https://dash.example.com";
        for raw in [
            listed,
            "https://dash.example.com , https://lab.example.com",
            "*,https://dash.example.com",
        ] {
            let app = router_with_cors(Some(raw));
            let (_, allowed) = acao(&app, listed).await;
            assert_eq!(allowed.as_deref(), Some(listed), "{raw:?}");
            let (_, allowed) = acao(&app, "https://evil.example").await;
            assert_eq!(allowed, None, "{raw:?}: an unlisted origin was allowed");
        }
        for raw in [None, Some(""), Some("   ")] {
            let (_, allowed) = acao(&router_with_cors(raw), listed).await;
            assert_eq!(allowed, None, "{raw:?}: the default is same-origin only");
        }
    }

    /// And the opt-out actually opts out — otherwise the fixture change is
    /// cosmetic and the visual-QA sweep stays intermittently red.
    #[tokio::test]
    async fn a_permissive_config_does_not_throttle() {
        let app = build_router_with_rate_limit(
            test_state(),
            crate::rate_limit::RateLimitConfig {
                requests_per_second: 100_000.0,
                burst_capacity: 100_000,
                trusted_proxies: crate::client_ip::TrustedProxies::default(),
            },
        );
        assert!(
            !burst_hits_429(app, 400).await,
            "a permissive config must serve a burst the default would reject"
        );
    }
}
