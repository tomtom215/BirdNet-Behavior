//! Branded sign-in page and session management (O-14).
//!
//! Adds `GET /login`, `POST /login`, and `POST /logout` — the cookie path
//! documented in [`crate::session`]. The auth wire is flipped:
//! [`crate::auth_middleware`] is the live gate for `/admin/*`, validating
//! the `bnb-session` cookie this page mints and enforcing the viewer/admin
//! role split on writes.
//!
//! ## Behaviour
//!
//! * `GET /login` renders the branded form (single visit, no redirect).
//! * `POST /login` validates the `CADDY_USER` / `CADDY_PWD` credentials,
//!   then issues `Set-Cookie: bnb-session=…`. Wrong credentials redirect
//!   back to `/login?error=1`.
//! * `POST /logout` clears the cookie and redirects to `/`.
//!
//! Successful sign-in mints a cookie the admin middleware then honours on
//! subsequent requests; signing out clears it.

use std::net::IpAddr;

use crate::routes::form::HtmxForm;
use axum::Router;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;

use birdnet_db::accounts::{self, SessionStore, UserStore};

use crate::client_ip::ClientIp;
use crate::routes::pages::escape_html;
use crate::session;
use crate::state::AppState;

static LOGIN_TEMPLATE: crate::seal::Sealed =
    crate::seal::Sealed::new(include_str!("../../templates/login.html"));

/// Mount the sign-in and sign-out routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout_submit))
}

/// `GET /login` — render the branded sign-in form.
async fn login_page(req: Request) -> Html<String> {
    let query = req.uri().query().unwrap_or_default();
    let error = query
        .split('&')
        .find_map(|p| p.strip_prefix("error="))
        .map(LoginError::from_code);
    // Decoded: the gate percent-encodes the original path and query into
    // `next=` (`?` arrives as `%3F`), so reading it raw sent every deep link
    // with a query string to a 404 after a correct password.
    let next = form_urlencoded::parse(query.as_bytes())
        .find_map(|(k, v)| (k == "next").then(|| v.into_owned()));
    let next = sanitize_next(next.as_deref()).to_string();

    Html(render_login(LoginContext {
        error,
        retry_after: None,
        next: &next,
    }))
}

/// `POST /login` — verify credentials and issue a v2 session cookie
/// bound to a freshly created row in the `sessions` table.
///
/// Credential verification falls back through three paths so the
/// transition from #89's basic-auth scaffolding is graceful:
///
/// 1. DB lookup: if a user with `form.username` exists and its
///    `pwd_argon2` verifies the submitted password, that's the user.
/// 2. `CADDY_USER`/`CADDY_PWD` env path: legacy basic-auth credentials
///    map onto the seed admin row. This is what makes the wire flip
///    survive the case where the bootstrap hasn't run yet.
/// 3. Anything else → `?error=1`.
async fn login_submit(
    State(state): State<AppState>,
    client: Option<Extension<ClientIp>>,
    vouched_by: Option<Extension<crate::client_ip::VouchedBy>>,
    scheme: Option<Extension<crate::request_scheme::RequestScheme>>,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    HtmxForm(form): HtmxForm<LoginForm>,
) -> Response {
    state
        .run_blocking(move |state| {
            // `Secure` follows this request, not the station's configuration; see
            // `request_scheme`.
            let secure = crate::request_scheme::cookie_secure(scheme.as_deref(), &headers);
            let next = sanitize_next(form.next.as_deref()).to_string();
            let device = DeviceFingerprint::from_request(client.as_deref(), &headers);
            // The throttle (O-6), before any hash is computed. A request with no
            // resolved address is a direct call in a test; it shares one bucket, as
            // it shares one bucket in the global limiter.
            let ip = client
                .as_ref()
                .map_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), |c| c.0.0);
            // The hop that named this address has a budget of its own, so a hop that
            // names a new address per attempt cannot buy unlimited guesses. Not when
            // nothing but the connection vouched (that *is* the client), and not for
            // loopback — see `login_throttle::VOUCHER_MAX_FAILURES`.
            let voucher = vouched_by
                .map(|v| v.0.0)
                .filter(|v| *v != ip && !v.is_loopback());
            let attempt = match state.login_throttle().begin(ip, voucher) {
                Ok(attempt) => attempt,
                Err(retry_after) => {
                    crate::audit::audit_user_id(
                        state,
                        None,
                        "auth.login.throttled",
                        Some(&form.username),
                        None,
                    );
                    tracing::warn!(
                        ip = %ip,
                        username = %form.username,
                        retry_after_secs = retry_after.as_secs(),
                        "sign-in refused: too many failed attempts from this address"
                    );
                    return throttled_response(retry_after, &next);
                }
            };
            let configured_env = match (std::env::var("CADDY_USER"), std::env::var("CADDY_PWD")) {
                (Ok(u), Ok(p)) if !u.is_empty() && !p.is_empty() => Some((u, p)),
                _ => None,
            };

            // Authenticate. The order matters: DB first, env-fallback second,
            // so an operator who has rotated their password in the UI doesn't
            // hit the env-fallback path with stale credentials.
            let auth_user_id = match authenticate(
                state,
                &form.username,
                &form.password,
                configured_env.as_ref(),
            ) {
                Authenticated::As(id) => id,
                Authenticated::Unavailable => {
                    // Not a guess, so not charged to the throttle: five of these
                    // would otherwise lock someone out of their own garden over a
                    // fault that was never theirs. Withdrawn, not `succeeded`: that
                    // forgets every failure the address has made, so a client with
                    // four wrong guesses got a fresh five by finding a moment the
                    // database was unreadable.
                    state.login_throttle().withdraw(attempt);
                    let query = format!("?error=lookup&next={}", urlencode_path(&next));
                    return Redirect::to(&format!("/login{query}")).into_response();
                }
                Authenticated::Rejected => {
                    // Wrong credentials, or no admin password configured at all.
                    // Bypass the gate when basic-auth would also have let the
                    // request through (no CADDY_USER + no DB admin password).
                    // The same fail-closed test as the middleware's bypass: a password
                    // whose bootstrap write failed, or a database that did not answer,
                    // is not "no password".
                    if configured_env.is_none()
                        && !crate::auth_middleware::admin_password_configured(state)
                    {
                        // The same name check as the middleware's bypass: a session minted
                        // here under a rebound name would carry the attacker straight past
                        // it on the next request.
                        // Over HTTP/2 the name is in the URI, not a `Host` header; reading
                        // only the header made this check pass for every such request.
                        let host = crate::open_admin_host::authority_of(&headers, &uri);
                        if !crate::open_admin_host::may_open_bypass(host.as_deref()) {
                            return crate::open_admin_host::refused(host.as_deref().unwrap_or(""));
                        }
                        return open_bypass_redirect(state, &next, &device, secure);
                    }
                    // The target carries the *submitted* username, not a verified one:
                    // "someone tried to sign in as admin sixty times last night" is the
                    // whole point, and a name that does not exist is as interesting as one
                    // that does. There is no actor id because there is no actor — that is
                    // why `audit_log.user_id` is nullable.
                    crate::audit::audit_user_id(
                        state,
                        None,
                        "auth.login.fail",
                        Some(&form.username),
                        None,
                    );
                    // Already counted by `begin`; dropping the attempt keeps it.
                    drop(attempt);
                    let query = format!("?error=1&next={}", urlencode_path(&next));
                    return Redirect::to(&format!("/login{query}")).into_response();
                }
            };
            state.login_throttle().succeeded(attempt);

            let ttl_ms = if form.remember.as_deref() == Some("1") {
                session::REMEMBER_ME_TTL_MS
            } else {
                session::default_ttl_ms()
            };

            // Mint a fresh session id, persist a row, and emit the bound v2 cookie.
            let session_id = session::generate_session_id();
            let expires_at = expires_at_for_ttl(ttl_ms);
            let create_result = state.with_db(|conn| {
                conn.create_session(
                    &session_id,
                    auth_user_id,
                    &expires_at,
                    device.user_agent.as_deref(),
                    device.ip_hash.as_deref(),
                )
            });
            if let Err(e) = create_result {
                // Not `error=1`. The password that got this far was *correct*; the
                // station could not write the session row (a full disk, a locked
                // database). Reporting that as "Incorrect username or password" sends
                // someone to retype a password that was never wrong, and enough
                // retries trip the throttle — so the station tells them they are
                // locked out of their own garden over a fault that is not theirs.
                tracing::error!(error = %e, "create_session failed during login");
                let query = format!("?error=session&next={}", urlencode_path(&next));
                return Redirect::to(&format!("/login{query}")).into_response();
            }

            // After the session row exists, so a success recorded here is one the
            // operator actually got. Credentials that verified but whose session
            // could not be persisted are a failed login from the outside.
            crate::audit::audit_user_id(
                state,
                Some(auth_user_id),
                "auth.login.ok",
                Some(&form.username),
                None,
            );

            let token = session::issue_token(&session_id, ttl_ms);
            redirect_with_cookie(&token, ttl_ms, &next, secure)
        })
        .await
}

/// Verify credentials against (DB row, hash) first, falling back to
/// (`CADDY_USER`, `CADDY_PWD`) env. Returns the user id of the verified
/// row (or the seed admin's id on env-fallback).
fn authenticate(
    state: &AppState,
    username: &str,
    password: &str,
    configured_env: Option<&(String, String)>,
) -> Authenticated {
    // Path 1: DB lookup.
    match state.with_read_db(|conn| conn.find_user_by_name(username)) {
        Ok(user) => {
            if user.disabled_at.is_some() {
                return Authenticated::Rejected;
            }
            let verifies = accounts::verify_password(&user.pwd_argon2, password).unwrap_or(false);
            if verifies {
                // Best-effort: rotate a legacy hash forward on successful
                // sign-in so the next basic-auth-free path doesn't have to.
                if accounts::is_legacy_password_hash(&user.pwd_argon2)
                    && let Ok(new_hash) = accounts::hash_password(password)
                {
                    let _ = state.with_db(|conn| conn.set_password(user.id, &new_hash));
                }
                return Authenticated::As(user.id);
            }
            // The account exists in SQLite and the submitted password did not
            // match its stored hash. Never fall through to CADDY_PWD: once an
            // admin rotates their password in the UI, a stale env password must
            // stop working immediately.
            return Authenticated::Rejected;
        }
        // The table answered: there is no such user. Fall through to the env path.
        Err(accounts::AccountsError::NotFound(_)) => {}
        // The table did not answer. That is not a wrong password, and saying so
        // sends someone to retype one that was never wrong.
        Err(e) => {
            tracing::error!(error = %e, "sign-in: the user could not be looked up");
            return Authenticated::Unavailable;
        }
    }

    // Path 2: CADDY_USER / CADDY_PWD env fallback. Only reachable when no DB
    // user row with that username exists (e.g. a custom CADDY_USER mapped onto
    // the seed admin row before migration).
    if let Some((u, p)) = configured_env
        && constant_time_eq(username.as_bytes(), u.as_bytes())
        && constant_time_eq(password.as_bytes(), p.as_bytes())
    {
        return match state.with_read_db(|conn| conn.find_user_by_name("admin")) {
            Ok(admin) if admin.disabled_at.is_none() => Authenticated::As(admin.id),
            Ok(_) | Err(accounts::AccountsError::NotFound(_)) => Authenticated::Rejected,
            Err(e) => {
                tracing::error!(error = %e, "sign-in: the seed admin could not be looked up");
                Authenticated::Unavailable
            }
        };
    }

    Authenticated::Rejected
}

/// The outcome of [`authenticate`]: three facts, because a station that could not
/// read its users is not a station whose user typed a wrong password.
enum Authenticated {
    /// The credentials verified; the user's id.
    As(i64),
    /// They did not, or the account is disabled.
    Rejected,
    /// The users could not be read, so nothing can be said about the credentials.
    Unavailable,
}

/// What we record about the device a session was minted on.
///
/// Both fields exist as columns and both were written as `NULL` at every call
/// site, so `/admin/accounts` listed every session as an anonymous row and the
/// "is one of these not mine?" question the page exists to answer could not be
/// asked. Filling them is the point of resolving a client address correctly:
/// an `ip_hash` taken from the peer would say "the reverse proxy" for every
/// session on every proxied station, which is worse than `NULL` because it
/// looks like an answer.
struct DeviceFingerprint {
    user_agent: Option<String>,
    ip_hash: Option<String>,
}

impl DeviceFingerprint {
    /// `client` is [`ClientIp`] as resolved by the rate-limit layer. It is
    /// `None` only when that layer did not run — a handler called directly in
    /// a test — and then no address is recorded rather than a wrong one.
    fn from_request(client: Option<&ClientIp>, headers: &axum::http::HeaderMap) -> Self {
        Self {
            user_agent: headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.chars().take(255).collect()),
            ip_hash: client.map(|c| session::hash_client_ip(c.0)),
        }
    }
}

/// Mint a session for `user_id` from the request that just proved the user,
/// and return the `Set-Cookie` value that hands it to the browser.
///
/// The wizard's password step and the accounts page's first "Set password"
/// use this: both turn an open station into an owned one, and the browser
/// that did it must leave with the session that owns it, or the next click
/// is a login prompt for a password the operator has typed once and has no
/// reason to remember was the one that took.
///
/// `None` if the session row could not be written; the caller then falls
/// back to a plain redirect (the login page still works).
pub(crate) fn mint_session_cookie(
    state: &AppState,
    user_id: i64,
    client: Option<&ClientIp>,
    scheme: Option<&crate::request_scheme::RequestScheme>,
    headers: &axum::http::HeaderMap,
) -> Option<String> {
    let device = DeviceFingerprint::from_request(client, headers);
    let ttl_ms = session::default_ttl_ms();
    let session_id = session::generate_session_id();
    let expires_at = expires_at_for_ttl(ttl_ms);
    state
        .with_db(|conn| {
            conn.create_session(
                &session_id,
                user_id,
                &expires_at,
                device.user_agent.as_deref(),
                device.ip_hash.as_deref(),
            )
        })
        .ok()?;
    let token = session::issue_token(&session_id, ttl_ms);
    Some(session::build_set_cookie(
        &token,
        ttl_ms,
        crate::request_scheme::cookie_secure(scheme, headers),
    ))
}

/// "Anyone can sign in" bypass — issued only when neither `CADDY_PWD` nor
/// a DB-stored admin password is configured. Mirrors the basic-auth
/// shape from #89: the surface is reachable on a freshly provisioned
/// station before the operator has chosen a password.
fn open_bypass_redirect(
    state: &AppState,
    next: &str,
    device: &DeviceFingerprint,
    secure: bool,
) -> Response {
    let session_id = session::generate_session_id();
    let Ok(admin) = state.with_read_db(|conn| conn.find_user_by_name("admin")) else {
        return Redirect::to(next).into_response();
    };
    let admin_id = admin.id;
    let expires_at = expires_at_for_ttl(session::default_ttl_ms());
    let _ = state.with_db(|conn| {
        conn.create_session(
            &session_id,
            admin_id,
            &expires_at,
            device.user_agent.as_deref(),
            device.ip_hash.as_deref(),
        )
    });
    let token = session::issue_token(&session_id, session::default_ttl_ms());
    redirect_with_cookie(&token, session::default_ttl_ms(), next, secure)
}

/// Compute the `sessions.expires_at` value for a given ttl. Stored as a
/// SQLite `datetime('now', '+N seconds')` text so comparisons line up
/// with the `WHERE expires_at > datetime('now')` clause in
/// `SessionStore::list_sessions`.
fn expires_at_for_ttl(ttl_ms: u64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0_i64, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
    let secs = i64::try_from(ttl_ms / 1000).unwrap_or(i64::MAX);
    let target = now_secs.saturating_add(secs);
    format_sqlite_datetime(target)
}

/// Format epoch seconds as SQLite's `YYYY-MM-DD HH:MM:SS` UTC. Avoids
/// pulling chrono in — same hand-roll as the weather poll's cutoff.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::many_single_char_names
)]
fn format_sqlite_datetime(secs: i64) -> String {
    let rem = secs.rem_euclid(86_400);
    let (year, m, d) = birdnet_core::civil::civil_from_days(secs.div_euclid(86_400));
    let hh = (rem / 3600) as u32;
    let mm = ((rem % 3600) / 60) as u32;
    let ss = (rem % 60) as u32;
    format!("{year:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}")
}

/// `POST /logout` — revoke the bound session row (if any) and clear
/// the cookie.
async fn logout_submit(State(state): State<AppState>, req: Request) -> Response {
    state
        .run_blocking(move |state| {
            let secure = crate::request_scheme::cookie_secure(
                req.extensions()
                    .get::<crate::request_scheme::RequestScheme>(),
                req.headers(),
            );
            // Pull the cookie from the request and revoke the bound session
            // before clearing the browser-side cookie. Failures are logged but
            // never block the redirect — the cookie still gets cleared.
            if let Some(token) = req
                .headers()
                .get(header::COOKIE)
                .and_then(|v| v.to_str().ok())
                .and_then(session::extract_token)
                && let Some(validated) = session::validate_token(token)
            {
                // The user id comes from the session row rather than from a
                // `RequestUser`: `/logout` is deliberately reachable without the auth
                // middleware, so a stale cookie can still be cleared.
                let user_id = state
                    .with_read_db(|conn| {
                        <_ as SessionStore>::find_active_session(conn, &validated.session_id)
                    })
                    .ok()
                    .map(|s| s.user_id);
                let _ = state.with_db(|conn| {
                    <_ as SessionStore>::revoke_session(conn, &validated.session_id)
                });
                crate::audit::audit_user_id(state, user_id, "auth.logout", None, None);
            }

            let mut resp = Redirect::to("/").into_response();
            let clear = session::build_clear_cookie(secure);
            if let Ok(val) = HeaderValue::from_str(&clear) {
                resp.headers_mut().append(header::SET_COOKIE, val);
            }
            resp
        })
        .await
}

fn redirect_with_cookie(token: &str, ttl_ms: u64, next: &str, secure: bool) -> Response {
    let mut resp = Redirect::to(next).into_response();
    let set_cookie = session::build_set_cookie(token, ttl_ms, secure);
    if let Ok(val) = HeaderValue::from_str(&set_cookie) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    *resp.status_mut() = StatusCode::SEE_OTHER;
    resp
}

fn sanitize_next(raw: Option<&str>) -> &str {
    // Only allow path-rooted redirects so an attacker can't smuggle in an
    // off-host URL via `next=`. Anything else falls back to the admin
    // overview.
    //
    // A browser reads a leading `/\` as `//` (the WHATWG URL parser treats `\`
    // as `/` in special schemes) and skips tabs and newlines inside a URL, so
    // `/\evil.example` and `/\t/evil.example` are off-site too. No path on this
    // station contains a backslash or a control character, so both are
    // refused outright rather than normalised.
    raw.filter(|s| {
        s.starts_with('/')
            && !s.starts_with("//")
            && !s.contains('\\')
            && !s.chars().any(char::is_control)
    })
    .unwrap_or("/admin/overview")
}

#[derive(Deserialize)]
struct LoginForm {
    username: String,
    password: String,
    #[serde(default)]
    remember: Option<String>,
    #[serde(default)]
    next: Option<String>,
}

/// `429` with the sign-in page rendered locked, and a `Retry-After` the
/// browser and any script can read.
fn throttled_response(retry_after: std::time::Duration, next: &str) -> Response {
    let secs = retry_after.as_secs().max(1);
    let html = render_login(LoginContext {
        error: None,
        retry_after: Some(retry_after),
        next,
    });
    (
        StatusCode::TOO_MANY_REQUESTS,
        [
            (header::RETRY_AFTER, secs.to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        Html(html),
    )
        .into_response()
}

/// "Try again in …" for the locked page: minutes above a minute, seconds
/// below, rounded up so the page never promises earlier than the throttle.
fn retry_phrase(retry_after: std::time::Duration) -> String {
    let secs = retry_after.as_secs().max(1);
    if secs >= 60 {
        format!("{} min", secs.div_ceil(60))
    } else {
        format!("{secs} s")
    }
}

/// Why the sign-in form is showing an error.
///
/// Two outcomes reached the same `?error=1` until 0.15.0, and one of them was
/// a lie: a correct password whose session row could not be written was
/// reported as a wrong password.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoginError {
    /// The username or the password did not verify.
    Credentials,
    /// The credentials verified, but the session could not be persisted.
    SessionWrite,
    /// The station could not read its users, so it could not check anything.
    Lookup,
}

impl LoginError {
    /// Read the `error=` query value. Anything unrecognised is treated as the
    /// credentials case, which is what every older link carries.
    fn from_code(code: &str) -> Self {
        match code {
            "session" => Self::SessionWrite,
            "lookup" => Self::Lookup,
            _ => Self::Credentials,
        }
    }

    /// What the form says. Neither message names the account that exists, and
    /// neither tells the reader to read a log.
    const fn message(self) -> &'static str {
        match self {
            Self::Credentials => "Incorrect username or password.",
            Self::SessionWrite => {
                "Your sign-in was correct, but the station could not start your \
                 session. Wait a moment and try again — if it keeps happening, \
                 the station may be out of disk space."
            }
            Self::Lookup => {
                "The station could not look up your account, so it could not check \
                 those details. Nothing says they are wrong. Wait a moment and try \
                 again — if it keeps happening, check the station."
            }
        }
    }
}

#[derive(Clone, Copy)]
struct LoginContext<'a> {
    /// `Some` when the form is showing an error, and which one.
    error: Option<LoginError>,
    /// `Some` when the address is throttled: the form renders disabled with
    /// the time until it may try again.
    retry_after: Option<std::time::Duration>,
    next: &'a str,
}

fn render_login(ctx: LoginContext<'_>) -> String {
    let station = std::env::var("BIRDNET_SITENAME").unwrap_or_else(|_| "station".to_string());
    let version = env!("CARGO_PKG_VERSION");
    let (error_class, error_body) = ctx.retry_after.map_or_else(
        || {
            ctx.error.map_or(("", String::new()), |e| {
                ("is-visible", e.message().to_string())
            })
        },
        |retry_after| {
            (
                "is-visible",
                format!(
                    "Too many attempts. Try again in {}.",
                    retry_phrase(retry_after)
                ),
            )
        },
    );
    let disabled = if ctx.retry_after.is_some() {
        " disabled"
    } else {
        ""
    };

    LOGIN_TEMPLATE
        .replace("{{title}}", "Sign in")
        .replace("{{station}}", &escape_html(&station))
        .replace("{{error_class}}", error_class)
        .replace("{{error_body}}", &escape_html(&error_body))
        .replace("{{next_path}}", &escape_html(ctx.next))
        .replace("{{rate_limited}}", disabled)
        .replace("{{version}}", version)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut result = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        result |= x ^ y;
    }
    result == 0
}

fn urlencode_path(s: &str) -> String {
    crate::urls::encode_path(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_login_substitutes_placeholders() {
        let html = render_login(LoginContext {
            error: Some(LoginError::Credentials),
            retry_after: None,
            next: "/admin/overview",
        });
        assert!(html.contains("is-visible"));
        assert!(html.contains("Incorrect username or password."));
        // The recovery hint must survive template edits: without it, an
        // operator locked out by the /admin closure has no on-screen route to
        // the credential, only a root grep they have no reason to know about.
        assert!(
            html.contains("Forgotten the password?"),
            "login page must offer a recovery route"
        );
        assert!(
            html.contains("CADDY_PWD") && html.contains("/etc/birdnet/birdnet.conf"),
            "the hint must name where the password actually lives"
        );
        assert!(
            html.contains("<code>admin</code>"),
            "the hint must name the username, which is not the one the installer used to print"
        );
        assert!(html.contains(r#"value="/admin/overview""#));
        assert!(!html.contains("{{"));
    }

    #[test]
    fn render_login_rate_limited_disables_submit() {
        let html = render_login(LoginContext {
            error: Some(LoginError::Credentials),
            retry_after: Some(std::time::Duration::from_secs(14 * 60 + 1)),
            next: "/admin/overview",
        });
        assert!(
            html.contains("Too many attempts. Try again in 15 min."),
            "{html}"
        );
        assert!(html.contains("disabled"));
    }

    #[test]
    fn the_retry_phrase_rounds_up_and_never_says_zero() {
        use std::time::Duration;
        assert_eq!(retry_phrase(Duration::from_secs(0)), "1 s");
        assert_eq!(retry_phrase(Duration::from_secs(59)), "59 s");
        assert_eq!(retry_phrase(Duration::from_secs(60)), "1 min");
        assert_eq!(retry_phrase(Duration::from_secs(61)), "2 min");
        assert_eq!(retry_phrase(Duration::from_secs(900)), "15 min");
    }

    #[test]
    fn render_login_clean_state_hides_alert() {
        let html = render_login(LoginContext {
            error: None,
            retry_after: None,
            next: "/admin/overview",
        });
        // The alert element is always rendered; the `is-visible` modifier
        // class is what makes it visible. Look at the rendered class attribute
        // rather than substring-matching "is-visible" (which also appears in
        // the template's HTML comments documenting the slot).
        assert!(html.contains(r#"class="login-alert ""#));
        assert!(!html.contains(r#"class="login-alert is-visible""#));
        assert!(!html.contains("{{"));
    }

    #[test]
    fn urlencode_preserves_path_chars() {
        assert_eq!(urlencode_path("/admin/overview"), "/admin/overview");
        assert_eq!(urlencode_path("/r?x=1"), "/r%3Fx%3D1");
    }

    #[test]
    fn constant_time_eq_matches_pairs() {
        assert!(constant_time_eq(b"admin", b"admin"));
        assert!(!constant_time_eq(b"admin", b"Admin"));
        assert!(!constant_time_eq(b"admin", b"adminx"));
    }

    #[test]
    fn sanitize_next_blocks_external_redirects() {
        assert_eq!(sanitize_next(Some("/admin/overview")), "/admin/overview");
        assert_eq!(sanitize_next(Some("/r/abc")), "/r/abc");
        assert_eq!(sanitize_next(Some("//evil.example/x")), "/admin/overview");
        assert_eq!(
            sanitize_next(Some("https://evil.example")),
            "/admin/overview"
        );
        assert_eq!(sanitize_next(None), "/admin/overview");
    }

    #[test]
    fn rotated_db_password_rejects_stale_caddy_pwd() {
        let conn = rusqlite::Connection::open_in_memory().expect("open");
        birdnet_db::migration::migrate(&conn).expect("migrate");
        let rotated = format!("rotated-secret-{}", std::process::id());
        let old_env_pwd = format!("stale-caddy-{}", std::process::id());
        let hash = accounts::hash_password(&rotated).expect("hash");
        conn.execute(
            "UPDATE users SET pwd_argon2 = ?1 WHERE username = 'admin'",
            [&hash],
        )
        .expect("update");
        let state = AppState::from_connection(conn, std::path::PathBuf::from(":memory:"));
        let env = ("admin".to_string(), old_env_pwd.clone());

        assert!(
            matches!(
                authenticate(&state, "admin", &old_env_pwd, Some(&env)),
                Authenticated::Rejected
            ),
            "stale CADDY_PWD must never sign in once admin has a different DB password"
        );
        assert!(
            matches!(
                authenticate(&state, "admin", &rotated, Some(&env)),
                Authenticated::As(_)
            ),
            "rotated DB password must still sign in"
        );
    }
}
