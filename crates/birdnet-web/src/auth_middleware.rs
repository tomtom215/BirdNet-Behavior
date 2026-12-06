//! Cookie-based auth middleware for the O-14 / O-15 wire flip.
//!
//! Sits in front of the `/admin/*` Router. Validates the v2 `bnb-session`
//! cookie, looks up the session row, and attaches a `RequestUser` to
//! the request extensions so handlers can read the authenticated identity
//! via the [`RequestUser`] extractor.
//!
//! ## Behaviour
//!
//! * Excluded paths (health checks, the detection WebSocket) bypass auth —
//!   see the `is_excluded` helper below.
//! * No `bnb-session` cookie or an unparseable / expired token →
//!   303 redirect to `/login?next=<original-path>`. POST / PATCH /
//!   DELETE under `/admin/*` falls back to 401 rather than a redirect
//!   because htmx doesn't follow `303`s on writes.
//! * Cookie validates but the bound session row is missing (revoked
//!   via the accounts UI) or expired → same as above.
//! * Cookie validates → attach the [`RequestUser`] and touch `last_seen`
//!   on the session row.
//!
//! ## "No admin password configured" bypass
//!
//! Preserves the #89 open-by-default contract: if neither `CADDY_PWD`
//! is set nor the seed admin row carries a real password hash, the
//! middleware lets the request through unauthenticated and attaches a
//! synthetic `RequestUser` mapped onto the seed admin id. Matches the
//! fresh-Pi "no password = open admin" contract.
//!
//! ## Private mode (O-4)
//!
//! [`apply_public`] is the second gate, in front of the *public* router. It
//! does nothing unless the station is in private mode; then every path that
//! [`crate::private_mode::is_open`] does not name needs the same session the
//! admin panel needs. It shares the cookie validation with the admin gate
//! (`session_user`) and differs in two places: it never open-bypasses (a
//! private station with no password answers `503` rather than serving the
//! garden to the internet), and it refuses API and WebSocket paths with a
//! `401` rather than a redirect, since nothing that calls them can follow
//! one to a form.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};

use birdnet_db::accounts::{self, Role, SessionStore, User, UserStore};

use crate::session;
use crate::state::AppState;

/// Identity attached to every request that passes the cookie middleware.
/// Handlers extract it via `Extension<RequestUser>` or via the
/// [`RequestUser`] axum extractor below.
#[derive(Debug, Clone)]
pub struct RequestUser {
    /// Authenticated user record loaded from the `users` table.
    pub user: User,
    /// Session token bound to this request (matches the `sessions.id` row).
    pub session_id: String,
}

impl RequestUser {
    /// Convenience: are we the admin role?
    #[must_use]
    pub const fn is_admin(&self) -> bool {
        matches!(self.user.role, Role::Admin)
    }
}

/// Axum extractor — pulls the [`RequestUser`] out of request extensions.
/// Handlers that need the authenticated identity take this as a parameter.
impl<S> FromRequestParts<S> for RequestUser
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, &'static str);

    // Reading an extension awaits nothing, so this returns a ready future
    // rather than an `async fn` body with no `.await` in it. The trait
    // declares the method `async`, which desugars to exactly this signature —
    // spelling it out is what lets the value be produced without a state
    // machine that never suspends.
    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> {
        std::future::ready(parts.extensions.get::<Self>().cloned().ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "request user missing — middleware not wired?",
        )))
    }
}

/// Per-route role check. Returns `Ok` for an admin user, `Err(403)` for
/// a viewer. Mutating `/admin/*` handlers call this at the top.
///
/// `Response` is large enough that clippy flags the `Err` arm; the box
/// keeps the result type compact without changing the call shape.
///
/// # Errors
///
/// Returns a `403` response when the role is `Viewer`.
pub fn require_admin(user: &RequestUser) -> Result<(), Box<Response>> {
    if user.is_admin() {
        return Ok(());
    }
    Err(Box::new(forbidden_response()))
}

fn forbidden_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<p>Forbidden — admin role required for this action.</p>",
    )
        .into_response()
}

/// Apply the cookie auth layer to an admin `Router`. Server callers do:
///
/// ```ignore
/// let admin = auth_middleware::apply(admin_router, state.clone());
/// ```
///
/// Returning a wrapped `Router` (vs a freestanding `Layer`) lets the
/// `Arc<AppState>` capture happen at the call site and keeps the
/// `FromFnLayer`'s stable-but-unnameable closure type out of the public
/// surface.
pub fn apply(admin: axum::Router<AppState>, state: AppState) -> axum::Router<AppState> {
    let shared = Arc::new(state);
    admin.layer(axum::middleware::from_fn(
        move |req: Request<Body>, next: Next| {
            let shared = Arc::clone(&shared);
            let fut: AuthFuture =
                Box::pin(async move { cookie_auth_middleware(req, next, &shared).await });
            fut
        },
    ))
}

/// Apply the private-mode gate to the public `Router` (O-4).
///
/// A no-op layer on an open station; on a private one, everything outside
/// [`crate::private_mode::is_open`] needs a session. See the module docs.
pub fn apply_public(public: axum::Router<AppState>, state: AppState) -> axum::Router<AppState> {
    let shared = Arc::new(state);
    public.layer(axum::middleware::from_fn(
        move |req: Request<Body>, next: Next| {
            let shared = Arc::clone(&shared);
            let fut: AuthFuture =
                Box::pin(async move { private_gate_middleware(req, next, &shared).await });
            fut
        },
    ))
}

/// Boxed-future type alias for the middleware closure.
type AuthFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;

async fn private_gate_middleware(request: Request<Body>, next: Next, state: &AppState) -> Response {
    if !state.private_mode() {
        return next.run(request).await;
    }
    let path = request.uri().path();
    if crate::private_mode::is_open(path, state.public_access()) {
        return next.run(request).await;
    }
    let original_path = request
        .uri()
        .path_and_query()
        .map_or_else(|| path.to_string(), ToString::to_string);
    let cookie = session_cookie(&request);
    // Both reads in one trip to the blocking pool: this runs on every request
    // a private station serves.
    let (configured, user) = state
        .run_blocking(move |state| {
            if admin_password_configured(state) {
                (true, session_user(cookie, state))
            } else {
                (false, None)
            }
        })
        .await;
    // Fail closed. The admin gate's open-bypass exists so a fresh Pi is
    // usable before anyone sets a password; a station the operator declared
    // private and then left without one must not quietly become the open
    // station they asked it not to be.
    if !configured {
        return private_without_password();
    }
    let Some(user) = user else {
        return no_store(refuse_private(&request, &original_path));
    };
    let mut req = request;
    req.extensions_mut().insert(user);
    no_store(next.run(req).await)
}

/// Mark a private station's response as not to be kept, unless the handler
/// already said what it wants.
///
/// The service worker (`static/sw.js`) is written to answer dashboard pages
/// stale-while-revalidate, which is right for an open station and wrong for a
/// private one: the cached copy would be the private dashboard, returned after
/// sign-out before the server could say `303 /login`. It is dormant today (it is
/// registered with a scope that covers no page; see the header of `sw.js`), so
/// this marking guards what could keep a page instead: the browser's own cache,
/// back-forward navigation and any proxy, all of which honour it, and the worker
/// should it ever be given a wider scope (it already declines to store anything
/// marked `no-store`). A handler that set its own `Cache-Control` (a clip, a
/// spectrogram, an image) keeps it: those carry a policy of their own.
///
/// Applied only where the gate is active. An open station's pages are public and
/// stay cacheable.
fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    response
}

/// The refusal a private station gives a request with no session.
///
/// Pages get the same `303` to the sign-in form the admin panel gives; the
/// API and the `WebSockets` get a `401`, because a JSON client or a socket
/// upgrade cannot do anything useful with a redirect to an HTML form.
fn refuse_private(request: &Request<Body>, original_path: &str) -> Response {
    if request.uri().path().starts_with("/api/") {
        let login = format!("/login?next={}", urlencode_path(original_path));
        return (
            StatusCode::UNAUTHORIZED,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            serde_json::json!({
                "error": "sign in required: this station is in private mode",
                "login": login,
            })
            .to_string(),
        )
            .into_response();
    }
    redirect_to_login(request, original_path)
}

/// What a private station with no admin password serves: nothing, and a
/// message saying why. `503` because the condition is the operator's to fix
/// and every probe that treats `5xx` as "not ready" is right to.
fn private_without_password() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        "<p>This station is in private mode but has no admin password, so nobody can sign in. \
         Set <code>CADDY_PWD</code> in the config or the environment and restart, \
         or unset <code>BIRDNET_PRIVATE_MODE</code>.</p>",
    )
        .into_response()
}

async fn cookie_auth_middleware(request: Request<Body>, next: Next, state: &AppState) -> Response {
    let path = request.uri().path();
    let original_path = request
        .uri()
        .path_and_query()
        .map_or_else(|| path.to_string(), ToString::to_string);

    // Excluded paths (health checks, websocket detection stream).
    if is_excluded(path) {
        return next.run(request).await;
    }

    // Every database read this gate makes, in one trip to the blocking pool,
    // in the order the checks below consume them.
    let private = state.private_mode();
    let cookie = session_cookie(&request);
    let (configured, synth, user) = state
        .run_blocking(move |state| {
            if admin_password_configured(state) {
                return (true, None, session_user(cookie, state));
            }
            if private {
                return (false, None, None);
            }
            synthesise_seed_admin(state).map_or_else(
                || (false, None, session_user(cookie, state)),
                |synth| (false, Some(synth), None),
            )
        })
        .await;

    // A private station with no password fails closed here as it does on the
    // public router. This router is not behind that gate, and the open bypass
    // below would otherwise hand a station its operator declared private —
    // whole-database download included — to anyone who reached its address.
    if private && !configured {
        return private_without_password();
    }

    // No admin password configured → open access. Synthesise a
    // RequestUser pointing at the seed admin so downstream handlers
    // still see an identity.
    if let Some(synth) = synth {
        // Only for a name no outside website can point here — otherwise DNS
        // rebinding turns "open on the LAN" into "open to every page anyone
        // in the house visits". See `open_admin_host`.
        let authority = crate::open_admin_host::request_authority(&request);
        if !crate::open_admin_host::may_open_bypass(authority.as_deref()) {
            tracing::warn!(
                host = authority.as_deref().unwrap_or(""),
                path = %path,
                "open-admin bypass refused for a rebindable Host name"
            );
            return crate::open_admin_host::refused(authority.as_deref().unwrap_or(""));
        }
        let mut req = request;
        req.extensions_mut().insert(synth);
        return next.run(req).await;
    }
    // If the bypass branch above didn't trigger (real password
    // configured, or no admin row yet) fall through to the
    // cookie-validation path.

    let Some(user) = user else {
        return redirect_to_login(&request, &original_path);
    };

    // Authorization: viewers are read-only on `/admin`. Every unsafe method
    // (POST / PATCH / DELETE / PUT) is gated through `require_admin`; safe
    // methods (GET / HEAD) stay open to any authenticated user. Centralising
    // the check here means a newly-added mutating handler is write-gated by
    // default instead of relying on each one to call `require_admin` (O-15
    // RBAC). Every `/admin` state change uses a non-safe method, so this
    // cleanly separates reads from writes.
    if !request.method().is_safe()
        && let Err(resp) = require_admin(&user)
    {
        tracing::info!(
            user = %user.user.username,
            method = %request.method(),
            path = %path,
            "RBAC: viewer denied admin write"
        );
        return *resp;
    }

    // Read-only is not read-everything. These GETs hand over the station's
    // credentials or its whole database (password hashes included), so a
    // viewer is refused them as it is refused a write.
    if request.method().is_safe()
        && !viewer_may_read(path)
        && let Err(resp) = require_admin(&user)
    {
        tracing::info!(
            user = %user.user.username,
            path = %path,
            "RBAC: viewer denied a credential-bearing read"
        );
        return *resp;
    }

    // A viewer's page is built by the same shell as the administrator's; say who
    // is reading so the nav leaves out what would answer them `403`.
    let viewer = !user.is_admin();
    let mut req = request;
    req.extensions_mut().insert(user);
    let mut response = next.run(req).await;
    if viewer {
        response
            .extensions_mut()
            .insert(crate::routes::admin::nav::ViewerView);
    }
    response
}

/// Whether a viewer may `GET` this admin path.
///
/// `false` for the reads that export what a viewer must not hold: the database
/// and its backups (every password hash and every stored credential), the
/// support bundle, the rules export (webhook URLs carry their tokens), an
/// audio source's own row and edit form (an RTSP URL carries its password),
/// the `birdnet.conf` lines the BirdNET-Pi import offers for download (the
/// station's keys, verbatim), and the diagnostics (`/admin/doctor`,
/// `/admin/doctor.json`: the MQTT broker's host, the certificate and CA paths,
/// the model and data directories), the process id the restart button
/// compares (`/admin/system/boot-id`: nothing a read-only account can use, since
/// it cannot press that button), and the live log (`/admin/system/logs`, the
/// stream, and `/admin/system/logs/page`, its viewer). The log is the one
/// surface that is not a rendering of settings: it carries whatever a
/// subsystem wrote while it ran — file and directory paths, host names and
/// addresses, the names of accounts that signed in, a camera's host — and none
/// of it is passed through the redaction the forms use, so "read-only" cannot
/// be made safe by masking it. A viewer is shown the pages that are renderings
/// of state, with their credentials masked, and not the stream.
/// The source's status pill (`/probe`) stays readable — the capture tab polls
/// it for everyone. The settings forms stay readable too, with every
/// credential masked (`settings::handler::load_settings_for`), and so does the
/// classifier panel, which hides its file paths from a viewer
/// (`classifier::panel`).
/// Explicit allow-list of `/admin/*` `GET` paths a read-only `Viewer` may read.
///
/// Default-deny: any new `/admin/*` route is refused to viewers unless
/// explicitly reviewed and added here. Sensitive administrative endpoints
/// (`/admin/accounts`, `/admin/audit`, `/admin/system/backups*`,
/// `/admin/support-bundle`, `/admin/doctor*`, `/admin/system/logs*`,
/// `/admin/https/local-ca.crt`, `/admin/rules/export`, `/admin/rules/list`,
/// `/admin/migrate/conf/lines`, `/admin/migrate/batches`, `/admin/debug/*`,
/// `/admin/audio/sources/<id>`) remain admin-only. `/onboarding` and
/// `/onboarding/done` are passed through on `GET` so their handlers can return
/// their dedicated 403 `"Setup needs an administrator."` refusal page (their
/// `POST` endpoints remain blocked by the unsafe-method gate above).
fn viewer_may_read(path: &str) -> bool {
    if matches!(
        path,
        "/station"
            | "/station/"
            | "/station/health"
            | "/station/capture"
            | "/station/alerts"
            | "/station/data"
            | "/station/settings"
            | "/onboarding"
            | "/onboarding/done"
            | "/admin"
            | "/admin/"
            | "/admin/overview"
            | "/admin/system"
            | "/admin/settings"
            | "/admin/audio"
            | "/admin/species"
            | "/admin/species/lists"
            | "/admin/species/filter-test"
            | "/admin/rules"
            | "/admin/notifications"
            | "/admin/backups"
            | "/admin/migrate"
            | "/admin/quality"
            | "/admin/classifier/panel"
            | "/admin/classifier/status"
    ) {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/admin/audio/sources/") {
        return rest.ends_with("/probe");
    }
    false
}

/// The request's `bnb-session` cookie, if it is present and its signature
/// and expiry check out. No database: the half of [`session_user`] that needs
/// the request, so the other half can run on the blocking pool without it.
fn session_cookie(request: &Request<Body>) -> Option<session::ValidatedToken> {
    request
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(session::extract_token)
        .and_then(session::validate_token)
}

/// `last_seen` is rewritten no more often than this. The Accounts page shows it
/// and nothing else reads it, so a minute of granularity is invisible; a request
/// used to rewrite it every time, under the lock the detection writer shares.
const TOUCH_AFTER_IDLE_SECS: u32 = 60;

/// The signed-in user behind a validated `bnb-session` cookie, if its session
/// row is live and its user not disabled. `None` covers every way of not
/// being signed in; the reason is logged at debug.
///
/// Shared by the admin gate and the private-mode gate so the two cannot
/// accept different cookies. Blocks on the database: call it from
/// [`AppState::run_blocking`].
fn session_user(
    validated: Option<session::ValidatedToken>,
    state: &AppState,
) -> Option<RequestUser> {
    let validated = validated?;

    let lookup = state.with_read_db(
        |conn| -> Result<(RequestUser, bool), accounts::AccountsError> {
            let session = conn.find_active_session(&validated.session_id)?;
            let user = conn.find_user(session.user_id)?;
            if user.disabled_at.is_some() {
                return Err(accounts::AccountsError::Invalid(
                    "user disabled".to_string(),
                ));
            }
            // Whether `last_seen` has gone stale is decided here, on the reader.
            // A failed check is "not due": the next request asks again.
            let touch_due = conn
                .session_touch_due(&validated.session_id, TOUCH_AFTER_IDLE_SECS)
                .unwrap_or(false);
            Ok((
                RequestUser {
                    user,
                    session_id: validated.session_id.clone(),
                },
                touch_due,
            ))
        },
    );

    match lookup {
        Ok((user, touch_due)) => {
            if touch_due {
                // The one write, and only once the stored value is a minute old.
                // Failure is non-fatal: the authentication already succeeded.
                let _ = state.with_db(|conn| SessionStore::touch_session(conn, &user.session_id));
            }
            Some(user)
        }
        Err(e) => {
            tracing::debug!(error = %e, "cookie auth: session/user lookup failed");
            None
        }
    }
}

fn is_excluded(path: &str) -> bool {
    matches!(path, "/api/v2/health" | "/api/v2/ws/detections") || path.starts_with("/api/v2/ws/")
}

/// Whether this station has an admin password at all.
///
/// `CADDY_PWD` in the environment, or a real Argon2 hash on the seed admin
/// row. `false` is the open station the middleware waves everyone through —
/// and the one the wizard must offer a password step to (DD-14).
///
/// Fails closed: `false` only when the database positively shows the seed
/// admin without a password *and* nothing says one was configured. It used to
/// read a failed database read as "no password" — the middleware's next read
/// could then succeed and synthesise the admin — and it could not see a
/// `CADDY_PWD` from `birdnet.conf` whose bootstrap write had failed, which
/// left the row empty: an operator's password-protected station, open to the
/// network. A station in either state is locked until the write succeeds or
/// the database answers, which is the safer of the two ways to be wrong.
pub fn admin_password_configured(state: &AppState) -> bool {
    // Either CADDY_PWD env is set OR the seed admin row carries a real
    // password hash. The bootstrap in `helpers::auth` keeps these in sync.
    let env_set = std::env::var("CADDY_PWD").is_ok_and(|v| !v.is_empty());
    if env_set || state.admin_bootstrap_failed() {
        return true;
    }
    state
        .with_read_db(|conn| conn.find_user_by_name("admin"))
        .map_or(true, |u| !accounts::is_legacy_password_hash(&u.pwd_argon2))
}

fn synthesise_seed_admin(state: &AppState) -> Option<RequestUser> {
    state
        .with_read_db(|conn| conn.find_user_by_name("admin"))
        .ok()
        .map(|user| RequestUser {
            user,
            // The synthetic session id is a fixed sentinel so audit logs
            // can distinguish "open-bypass" requests from real sessions.
            // It is never written to the sessions table.
            session_id: "open-bypass".to_string(),
        })
}

fn redirect_to_login(request: &Request<Body>, original_path: &str) -> Response {
    // For non-GET methods, htmx doesn't follow 303s on writes — return
    // 401 with an `HX-Redirect` header so client-side htmx can hop us
    // back to /login. Plain GETs get a real 303.
    if request.method().is_safe() {
        let next = urlencode_path(original_path);
        return Redirect::to(&format!("/login?next={next}")).into_response();
    }

    let next = urlencode_path(original_path);
    let target = format!("/login?next={next}");
    (
        StatusCode::UNAUTHORIZED,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::HeaderName::from_static("hx-redirect"), &target),
            (axum::http::HeaderName::from_static("location"), &target),
        ],
        "<p>Sign in required.</p>",
    )
        .into_response()
}

fn urlencode_path(s: &str) -> String {
    crate::urls::encode_path(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The nav hides exactly what the gate refuses: every entry a viewer's nav
    /// leaves out answers a viewer `403`, so no link in it is a dead one.
    #[test]
    fn every_entry_hidden_from_a_viewer_is_refused_to_a_viewer() {
        for key in crate::routes::admin::nav::VIEWER_HIDDEN {
            let nav = crate::routes::admin::nav::ADMIN_NAV
                .iter()
                .find(|n| n.key == *key)
                .expect("a nav key");
            assert!(
                !viewer_may_read(nav.path),
                "{} is hidden from a viewer's nav but the gate lets a viewer GET it",
                nav.path
            );
        }
    }

    #[test]
    fn viewer_rbac_is_default_deny_for_sensitive_and_unknown_admin_routes() {
        for forbidden in [
            "/admin/accounts",
            "/admin/audit",
            "/admin/system/backups",
            "/admin/system/backups/birds.db.bak",
            "/admin/system/backup/full",
            "/admin/https/local-ca.crt",
            "/admin/rules/list",
            "/admin/rules/export",
            "/admin/migrate/batches",
            "/admin/migrate/conf/lines",
            "/admin/doctor",
            "/admin/doctor.json",
            "/admin/system/logs",
            "/admin/debug/pprof/profile",
            "/admin/some-future-route",
        ] {
            assert!(
                !viewer_may_read(forbidden),
                "viewer must be refused {forbidden}"
            );
        }
        for allowed in [
            "/admin/overview",
            "/admin/settings",
            "/admin/classifier/panel",
            "/admin/audio/sources/cam1/probe",
        ] {
            assert!(viewer_may_read(allowed), "viewer should read {allowed}");
        }
    }

    #[test]
    fn excluded_paths_match_basic_auth() {
        assert!(is_excluded("/api/v2/health"));
        assert!(is_excluded("/api/v2/ws/detections"));
        assert!(is_excluded("/api/v2/ws/spectrogram"));
        assert!(!is_excluded("/admin/overview"));
        assert!(!is_excluded("/"));
    }

    #[test]
    fn urlencode_preserves_admin_path() {
        assert_eq!(urlencode_path("/admin/overview"), "/admin/overview");
    }

    #[test]
    fn forbidden_response_is_403() {
        let resp = forbidden_response();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    fn fake_request_user(role: Role) -> RequestUser {
        RequestUser {
            user: User {
                id: 1,
                username: "tester".to_string(),
                pwd_argon2: String::new(),
                role,
                label: None,
                created_at: "2026-05-29".to_string(),
                disabled_at: None,
            },
            session_id: "sess_test".to_string(),
        }
    }

    #[test]
    fn require_admin_allows_admin_denies_viewer() {
        assert!(require_admin(&fake_request_user(Role::Admin)).is_ok());
        let denied = require_admin(&fake_request_user(Role::Viewer));
        let resp = denied.expect_err("a viewer must be denied admin actions");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn admin_write_gate_targets_unsafe_methods() {
        use axum::http::Method;
        // The /admin write-gate fires on `!method.is_safe()`: reads stay
        // open to any authenticated user (admin or viewer); writes require
        // the admin role. Locks in the read/write classification the
        // middleware relies on so a future http-crate bump can't silently
        // re-class a method.
        assert!(Method::GET.is_safe());
        assert!(Method::HEAD.is_safe());
        assert!(!Method::POST.is_safe());
        assert!(!Method::PATCH.is_safe());
        assert!(!Method::DELETE.is_safe());
        assert!(!Method::PUT.is_safe());
    }
}
