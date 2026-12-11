//! The **gated Station management tabs** — Capture · Alerts · Data · Settings ·
//! Access (v3 spine, `Station_home.html`).
//!
//! These fold the twelve flat `/admin/*` pages into the six-group Station home.
//! The public Health tab lives in [`super::station`]; these five are the gated
//! "toolbox". They are mounted **inside the admin router**
//! ([`crate::routes::admin::router`]) so they inherit the same cookie-session
//! gate as `/admin/*`, but they render through the **main** shell (via
//! `render_page_for_request`) with the shared Station sub-tab row, so the
//! toolbox feels like one home rather than a separate admin app.
//!
//! Each tab re-composes the *existing* admin render bodies (audio sources,
//! species lists, alert rules, notification history, backups, import, quality,
//! accounts) plus task-scoped slices of the settings form — so the real forms
//! and their HTMX wiring are reused verbatim and keep posting to their existing
//! `/admin/...` action endpoints; only the page GETs move. The connective
//! tissue (ledes, the danger zone, the kiosk launcher) uses the mock's `st-*`
//! card treatment.
//!
//! Honest omissions (Wave D): the per-source live state-chip / 24 h uptime /
//! retry line need capture-supervisor status the web layer can't see yet; the
//! "bind to localhost" network toggle has no web backend (it's a launch/OS
//! concern) and so is described, not faked.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Html;
use axum::{Router, routing::get};

use super::station::station_head;
use crate::auth_middleware::RequestUser;
use crate::routes::admin::settings::extra::Group;
use crate::routes::admin::settings::render::{
    SETTINGS_FORM_CSS, Section, render_section_form_with,
};
use crate::routes::pages::render_page_for_request;
use crate::state::AppState;

/// The display-preferences card (theme · density · motion · contrast), saved to
/// this device's `localStorage`. Self-contained (its own scoped style + script);
/// the inline script is nonce-stamped by the security layer like any other.
static DISPLAY_PREFS_HTML: crate::seal::Sealed = crate::seal::Sealed::new(include_str!(
    "../../../../templates/_partial_display_prefs.html"
));

/// Mount the five gated Station tabs.
///
/// Merged into the admin router so the cookie-session gate applies (the page
/// GETs move under `/station/...`; the admin action/partial endpoints keep their
/// `/admin/...` paths).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/station/capture", get(capture_page))
        .route("/station/alerts", get(alerts_page))
        .route("/station/data", get(data_page))
        .route("/station/settings", get(settings_page))
        .route("/station/access", get(access_page))
}

/// The assembled tab, or — when the task that assembled it panicked — the tab
/// strip over a plain statement that it could not be built.
///
/// This was `.unwrap_or_default()`: a panic in any of the five builders
/// answered `200` with an empty body inside the shell, a Station page with no
/// tabs and nothing on it, which is not an error anyone can read. The strip is
/// kept so the reader can leave for another tab.
fn built(tab: &str, what: &str, joined: Result<String, tokio::task::JoinError>) -> String {
    joined.unwrap_or_else(|e| {
        tracing::error!(error = %e, tab, "station tab: the task that builds the page failed");
        format!(
            "{}{}",
            station_head(tab, "", ""),
            crate::routes::pages::error_states::could_not_load(what)
        )
    })
}

/// Render assembled `content` through the main shell with Station active.
fn page(content: &str, headers: &HeaderMap) -> Html<String> {
    render_page_for_request("Settings", content, "station", headers)
}

// ───────────────────────────────────────────────────────────────────────────
// Capture · "what am I recording?"
// ───────────────────────────────────────────────────────────────────────────

/// `?allow=` on the Capture tab: a bird's name to fill into the Always allowed field, from the
/// range filter's "Held back" answer (UIR-37).
#[derive(serde::Deserialize)]
struct CaptureQuery {
    allow: Option<String>,
}

/// The name a link may put into the Always allowed field: letters, spaces and the marks bird
/// names use (hyphen, apostrophe, full stop), at most 80 characters. Anything else is not filled
/// in at all, rather than filled in escaped: nothing a link carries should reach the form unless
/// it could be a name.
fn allow_prefill(raw: Option<&str>) -> Option<String> {
    let name = raw?.trim();
    let is_name = !name.is_empty()
        && name.chars().count() <= 80
        && name
            .chars()
            .all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '\'' | '’' | '.'));
    is_name.then(|| name.to_owned())
}

async fn capture_page(
    State(state): State<AppState>,
    user: crate::auth_middleware::RequestUser,
    axum::extract::Query(q): axum::extract::Query<CaptureQuery>,
    headers: HeaderMap,
) -> Html<String> {
    let allow = allow_prefill(q.allow.as_deref());
    let content = built(
        "capture",
        "the Capture tab",
        tokio::task::spawn_blocking(move || build_capture(&state, &user, allow.as_deref())).await,
    );
    page(&content, &headers)
}

fn build_capture(
    state: &AppState,
    user: &crate::auth_middleware::RequestUser,
    allow: Option<&str>,
) -> String {
    let settings = crate::routes::admin::settings::handler::load_settings_for(state, Some(user));
    let defaults = state.classifier_setup().model_defaults();
    let section_form = |sections: &[Section]| {
        settings.as_ref().map_or_else(
            |e| crate::routes::admin::settings::handler::unreadable_notice(e),
            |s| render_section_form_with(s, sections, state.names(), defaults),
        )
    };
    format!(
        r#"{tabs}
<h2 class="st-h3" id="classifier">Bird-identifying model</h2>
{classifier}
<h2 class="st-h3" id="audio">Audio sources</h2>
{sources}
{folder_note}
<h2 class="st-h3" id="species">Which birds count <span class="st-h3-note">· <a href="/admin/species/test">preview the filter</a> before it affects live detections</span></h2>
{species}
<h2 class="st-h3" id="detection">Capture settings <span class="st-h3-note">· the single home for the detection threshold</span></h2>
{settings_css}
{form}"#,
        tabs = station_head(
            "capture",
            "What your station is listening to, and which birds it keeps.",
            "Add microphones or camera streams, tune which species count, and set how sure the model must be.",
        ),
        classifier = crate::routes::admin::classifier::host_html(state, user.is_admin()),
        sources = crate::routes::admin::audio::sources_body(state, user.is_admin()),
        folder_note = crate::watch_folder::capture_note(state.watch_dir().as_deref()),
        species = crate::routes::admin::species::handler::species_body(state, allow),
        settings_css = SETTINGS_FORM_CSS,
        form = section_form(&[
            Section::Audio,
            Section::Location,
            Section::Detection,
            Section::Extra(Group::Filters),
        ]),
    )
}

// ───────────────────────────────────────────────────────────────────────────
// Alerts · "tell me when…"
// ───────────────────────────────────────────────────────────────────────────

async fn alerts_page(
    State(state): State<AppState>,
    user: crate::auth_middleware::RequestUser,
    headers: HeaderMap,
) -> Html<String> {
    let content = built(
        "alerts",
        "the Alerts tab",
        tokio::task::spawn_blocking(move || build_alerts(&state, &user)).await,
    );
    page(&content, &headers)
}

fn build_alerts(state: &AppState, user: &crate::auth_middleware::RequestUser) -> String {
    let settings = crate::routes::admin::settings::handler::load_settings_for(state, Some(user));
    let defaults = state.classifier_setup().model_defaults();
    let section_form = |sections: &[Section]| {
        settings.as_ref().map_or_else(
            |e| crate::routes::admin::settings::handler::unreadable_notice(e),
            |s| render_section_form_with(s, sections, state.names(), defaults),
        )
    };
    format!(
        r#"{tabs}
<div id="rules">{rules}</div>
<h2 class="st-h3" id="channels">Channels — send a test</h2>
{channels}
<h2 class="st-h3" id="notifications">Where alerts flow</h2>
{settings_css}
{form}
{recent}"#,
        tabs = station_head(
            "alerts",
            "Get a nudge when something special happens",
            "— build a rule, pick where it goes, and send yourself a test before you rely on it.",
        ),
        rules = crate::routes::admin::rules::rules_body(),
        channels = crate::routes::admin::notification_test::channels_test_body(state),
        settings_css = SETTINGS_FORM_CSS,
        form = section_form(&[
            Section::Notifications,
            Section::Extra(Group::AlertLimits),
            Section::Extra(Group::Mqtt),
            Section::Email,
        ]),
        recent = crate::routes::admin::notifications::recent_body(state),
    )
}

// ───────────────────────────────────────────────────────────────────────────
// Data · "keep it safe / bring it in"
// ───────────────────────────────────────────────────────────────────────────

async fn data_page(
    State(state): State<AppState>,
    user: crate::auth_middleware::RequestUser,
    headers: HeaderMap,
) -> Html<String> {
    let content = built(
        "data",
        "the Data tab",
        tokio::task::spawn_blocking(move || build_data(&state, &user)).await,
    );
    page(&content, &headers)
}

fn build_data(state: &AppState, user: &crate::auth_middleware::RequestUser) -> String {
    let settings = crate::routes::admin::settings::handler::load_settings_for(state, Some(user));
    let defaults = state.classifier_setup().model_defaults();
    let schedule = settings.as_ref().map_or_else(
        |e| crate::routes::admin::settings::handler::unreadable_notice(e),
        |s| {
            render_section_form_with(
                s,
                &[Section::Extra(Group::Backups)],
                state.names(),
                defaults,
            )
        },
    );
    format!(
        r#"{tabs}
<div id="backups">{backups}</div>
{settings_css}
{schedule}
<h2 class="st-h3" id="import">Bring your history with you</h2>
{import}
<div id="quality">{quality}</div>
<div class="card" id="phantoms-section">{phantoms}</div>"#,
        tabs = station_head(
            "data",
            "Protect your records, bring in your history, and check the data's trustworthy.",
            "Backups bundle the database and recordings; import folds a BirdNET-Pi <span class=\"mono\">birds.db</span> in with its original dates intact.",
        ),
        settings_css = SETTINGS_FORM_CSS,
        backups = crate::routes::admin::backup_recovery::backups_body(state),
        import = crate::routes::admin::migration::migration_body(state),
        quality = crate::routes::admin::quality::quality_body(state),
        phantoms = crate::routes::admin::quality::render_phantoms_or_error(
            crate::routes::admin::quality::load_phantoms(state),
            state.nearby().as_deref(),
        ),
    )
}

// ───────────────────────────────────────────────────────────────────────────
// Settings · "my preferences"
// ───────────────────────────────────────────────────────────────────────────

async fn settings_page(
    State(state): State<AppState>,
    user: crate::auth_middleware::RequestUser,
    headers: HeaderMap,
) -> Html<String> {
    let content = built(
        "settings",
        "the Settings tab",
        tokio::task::spawn_blocking(move || build_settings(&state, &user)).await,
    );
    page(&content, &headers)
}

fn build_settings(state: &AppState, user: &crate::auth_middleware::RequestUser) -> String {
    let settings = crate::routes::admin::settings::handler::load_settings_for(state, Some(user));
    let defaults = state.classifier_setup().model_defaults();
    let section_form = |sections: &[Section]| {
        settings.as_ref().map_or_else(
            |e| crate::routes::admin::settings::handler::unreadable_notice(e),
            |s| render_section_form_with(s, sections, state.names(), defaults),
        )
    };
    format!(
        r#"{tabs}
<h2 class="st-h3">Display <span class="st-h3-note">· saved on this device only</span></h2>
{display}
<h2 class="st-h3" id="station-system">Station &amp; system</h2>
{settings_css}
{form}
<h2 class="st-h3" id="kiosk">Wall display</h2>
<div class="bnb-card pad">
  <div class="section-header"><div><div class="bnb-eyebrow">Kiosk mode</div><h2 class="sh-h">A screen for the wall</h2></div><a class="bnb-btn ghost" href="/kiosk">Launch →</a></div>
  <div class="st-card-lede">A full-screen, auto-refreshing display for a dedicated screen — latest detections and the live signal. Press <span class="mono">Esc</span> to exit.</div>
</div>"#,
        tabs = station_head(
            "settings",
            "Your preferences — the look, the station identity, and the wall display.",
            "",
        ),
        display = DISPLAY_PREFS_HTML.as_str(),
        settings_css = SETTINGS_FORM_CSS,
        form = section_form(&[
            Section::System,
            Section::Extra(Group::Storage),
            Section::Extra(Group::Online),
        ]),
    )
}

// ───────────────────────────────────────────────────────────────────────────
// Access · "who can get in"
// ───────────────────────────────────────────────────────────────────────────

async fn access_page(
    State(state): State<AppState>,
    request_user: RequestUser,
    scheme: Option<axum::Extension<crate::request_scheme::RequestScheme>>,
    headers: HeaderMap,
) -> Html<String> {
    let https = crate::routes::admin::https::request_is_https(scheme.as_ref());
    let content = built(
        "access",
        "the Access tab",
        tokio::task::spawn_blocking(move || build_access(&state, &request_user, https)).await,
    );
    page(&content, &headers)
}

fn build_access(state: &AppState, request_user: &RequestUser, https: bool) -> String {
    format!(
        r#"{tabs}
<div id="accounts">{accounts}</div>
{https_card}
<div id="danger-zone">{danger}</div>"#,
        tabs = station_head(
            "access",
            "Who can change your station's settings.",
            "Viewing the dashboard is open; only the toolbox is gated.",
        ),
        https_card = crate::routes::admin::https::card(state, https),
        accounts = crate::routes::admin::accounts::accounts_body(state, request_user),
        danger = danger_zone(),
    )
}

/// The Access danger zone — the lockout warning around the network/auth knobs.
///
/// Described, not faked: the "bind to localhost" toggle is a launch/OS concern
/// with no web backend, and a password reset prints a one-time link on the
/// device's own console — so this lists them with the lockout caveat rather than
/// shipping a switch that would do nothing.
const fn danger_zone() -> &'static str {
    r#"<div class="bnb-card pad st-danger" data-screen-label="Danger zone">
  <div class="bnb-eyebrow">Danger zone · expert only</div>
  <div class="st-warn">⚠ Network &amp; auth changes can <b>lock you out of the web interface</b>. Recovering then means plugging a monitor &amp; keyboard into the device, or connecting over SSH. If you're not certain, leave these as they are.</div>
  <div class="st-list-row"><div class="lr-main"><div>Bind the dashboard to this device only</div><div class="lr-sub">a launch / OS-firewall setting — makes the station reachable only from the device it runs on</div></div></div>
  <div class="st-list-row"><div class="lr-main"><div>Reset the admin password</div><div class="lr-sub">prints a one-time reset link on the device's own console (needs physical or SSH access)</div></div></div>
</div>"#
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page-building task that panicked answered an empty 200. The panic is
    /// real here — `spawn_blocking` is what turns it into the `JoinError` the
    /// handlers see — and the output is what the reader gets in the shell.
    #[tokio::test]
    async fn a_tab_whose_task_panicked_says_it_could_not_be_built() {
        let panicked =
            tokio::task::spawn_blocking(|| -> String { panic!("probe: builder panicked") }).await;
        assert!(panicked.is_err(), "the probe must produce a JoinError");
        let html = built("capture", "the Capture tab", panicked);
        assert!(html.contains("We couldn't load the Capture tab."), "{html}");
        assert!(
            html.contains("/station/alerts"),
            "the tab strip must survive so the reader can leave: {html}"
        );

        // The counterpart: a page that was built is returned as it was.
        let ok = tokio::task::spawn_blocking(|| "<p>built</p>".to_owned()).await;
        assert_eq!(built("capture", "the Capture tab", ok), "<p>built</p>");
    }

    fn test_state() -> AppState {
        let conn = rusqlite::Connection::open_in_memory().expect("open in-memory");
        birdnet_db::migration::migrate(&conn).expect("migrate schema");
        AppState::from_connection(conn, std::path::PathBuf::from(":memory:"))
    }

    fn admin(state: &AppState) -> crate::auth_middleware::RequestUser {
        use birdnet_db::accounts::UserStore as _;
        crate::auth_middleware::RequestUser {
            user: state
                .with_db(|c| c.find_user_by_name("admin"))
                .expect("seed admin"),
            session_id: "test".into(),
        }
    }

    #[test]
    fn capture_folds_sources_species_and_the_detection_threshold() {
        let state = test_state();
        let html = build_capture(&state, &admin(&state), None);
        assert!(html.contains(r#"class="bnb-subtab active""#));
        assert!(html.contains(r#"href="/station/capture""#));
        // The detection threshold's single canonical home is here.
        assert!(html.contains("confidence_threshold"));
        // Species filter + its safe-preview link.
        assert!(html.contains("/admin/species/test"));
        // The settings slice posts to the real, unchanged endpoint.
        assert!(html.contains(r#"hx-post="/admin/settings""#));
    }

    #[test]
    fn alerts_folds_rules_channels_and_recent_sends() {
        let state = test_state();
        let html = build_alerts(&state, &admin(&state));
        assert!(html.contains("Alert Rules"));
        assert!(html.contains(r#"hx-post="/admin/settings""#));
    }

    #[test]
    fn data_folds_backups_import_and_quality() {
        let state = test_state();
        let html = build_data(&state, &admin(&state));
        assert!(html.contains("BirdNET-Pi"));
        assert!(html.contains(r#"href="/station/data""#));
    }

    #[test]
    fn settings_folds_display_prefs_and_the_kiosk_launcher() {
        let state = test_state();
        let html = build_settings(&state, &admin(&state));
        // Exactly once: the card's script finds its root with
        // `getElementById`, which returns the first match. A heading above
        // the card carried the same id, so every control bound to the
        // heading and none of them did anything.
        assert_eq!(html.matches(r#"id="display-prefs""#).count(), 1);
        assert!(html.contains(r#"href="/kiosk""#));
        // The detection threshold is NOT duplicated here — Capture owns it.
        assert!(!html.contains("confidence_threshold"));
    }

    #[test]
    fn access_danger_zone_carries_the_lockout_warning() {
        let html = danger_zone();
        assert!(html.contains("st-danger"));
        assert!(html.contains("lock you out"));
        // Honest: the controls are described, not faked into dead switches.
        assert!(!html.contains("st-sw"));
    }
}
