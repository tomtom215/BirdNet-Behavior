//! Admin alert-rules management routes.
//!
//! Alert rules let users define conditional actions that fire whenever a
//! detection matches a set of criteria (species, confidence, time window,
//! day of week).  Three action types are supported:
//!
//! - **webhook** — HTTP POST/GET to a user-supplied URL.
//! - **log** — emit a structured `INFO` log entry (useful with log exporters).
//! - **suppress** — block all other notifications (Apprise, email, MQTT) for
//!   this particular detection event.
//!
//! | Path | Method | Purpose |
//! |------|--------|---------|
//! | `/admin/rules` | GET | Rules list page |
//! | `/admin/rules/list` | GET | HTMX partial — rules table |
//! | `/admin/rules` | POST | Create new rule (HTMX form) |
//! | `/admin/rules/{id}/delete` | POST | Delete rule |
//! | `/admin/rules/{id}/toggle` | POST | Enable / disable rule |
//! | `/admin/rules/export` | GET | Download the rule set as JSON |
//! | `/admin/rules/import` | POST | Add rules from a pasted JSON rule set |
//! | `/admin/rules/{id}/test` | POST | Fire one rule now and report the result |

use std::fmt::Write as _;

use crate::routes::form::HtmxForm;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Html;
use axum::{Router, routing::get};
use serde::Deserialize;

use birdnet_db::alert_rules::{
    AlertAction, DEFAULT_COOLDOWN_SECS, EXPORT_VERSION, Imported, MAX_COOLDOWN_SECS, NewAlertRule,
    RuleSet, WebhookAuth, delete_rule, from_export, insert_rule, list_rules, to_export,
    toggle_rule,
};

use crate::auth_middleware::RequestUser;
use crate::routes::pages::escape_html;
use crate::routes::pages::toast::{self, Toast};
use crate::state::AppState;

/// Mount alert-rules admin routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/admin/rules", get(rules_page).post(create_rule))
        .route("/admin/rules/list", get(rules_list_partial))
        .route(
            "/admin/rules/{id}/delete",
            axum::routing::post(delete_rule_handler),
        )
        .route(
            "/admin/rules/{id}/toggle",
            axum::routing::post(toggle_rule_handler),
        )
        .route("/admin/rules/export", get(export_rules))
        .route("/admin/rules/import", axum::routing::post(import_rules))
        .route("/admin/rules/{id}/test", axum::routing::post(test_rule))
        .route(
            "/admin/metric-rules",
            axum::routing::post(create_metric_rule),
        )
        .route("/admin/metric-rules/list", get(metric_rules_list_partial))
        .route(
            "/admin/metric-rules/{id}",
            axum::routing::delete(delete_metric_rule_handler),
        )
        .route(
            "/admin/metric-rules/{id}/toggle",
            axum::routing::post(toggle_metric_rule_handler),
        )
}

// ---------------------------------------------------------------------------
// Export / import
// ---------------------------------------------------------------------------

/// Query for [`export_rules`].
#[derive(Debug, Deserialize)]
struct ExportQuery {
    /// `1`/`true` to include credentials in the download.
    #[serde(default)]
    secrets: Option<String>,
}

/// `GET /admin/rules/export` — the rule set as a JSON attachment.
///
/// Credentials are replaced with `***REDACTED***` unless `?secrets=1` is
/// passed. Redacting by default is what makes the ordinary export something an
/// operator can paste into a forum thread when asking for help; the opt-in is
/// for moving a station or restoring a backup.
async fn export_rules(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<ExportQuery>,
) -> Result<axum::response::Response, StatusCode> {
    let include_secrets = matches!(q.secrets.as_deref(), Some("1" | "true" | "yes" | "on"));
    // Propagated, not defaulted. An export is what an operator keeps as the
    // backup of their rules, and a failed read produced a well-formed file
    // with `"rules": []` in it — a backup that restores to nothing.
    let (rules, metric_rules) = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| {
            Ok::<_, String>((
                list_rules(conn).map_err(|e| e.to_string())?,
                birdnet_db::metric_rules::list(conn).map_err(|e| e.to_string())?,
            ))
        })
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    .map_err(|e| {
        tracing::error!(error = %e, "alert rule export could not read the rules");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let set = RuleSet {
        version: EXPORT_VERSION,
        redacted: !include_secrets,
        rules: rules
            .iter()
            .map(|r| to_export(r, include_secrets))
            .collect(),
        // No `include_secrets` here: a metric rule is a measurement, a
        // direction and a number, with no credential to withhold.
        metric_rules: metric_rules
            .iter()
            .map(birdnet_db::metric_rules::to_export)
            .collect(),
    };
    let body = serde_json::to_string_pretty(&set).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    if include_secrets {
        tracing::warn!(
            rules = set.rules.len(),
            "alert rules exported *with* credentials"
        );
    }
    tracing::info!(
        rules = set.rules.len(),
        metric_rules = set.metric_rules.len(),
        version = set.version,
        "rule set exported"
    );

    axum::response::Response::builder()
        .header("Content-Type", "application/json; charset=utf-8")
        .header(
            "Content-Disposition",
            "attachment; filename=\"alert-rules.json\"",
        )
        // The redacted form still names hosts and species; the unredacted form
        // is a credential file. Neither belongs in a shared cache.
        .header("Cache-Control", "no-store")
        .body(body.into())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// Form for [`import_rules`].
#[derive(Debug, Deserialize)]
struct ImportForm {
    /// The pasted JSON rule set.
    rules_json: String,
}

/// What an import did, in a form the handler can render and a test can assert.
#[derive(Debug, PartialEq, Eq)]
struct ImportOutcome {
    /// Detection rules inserted.
    added: usize,
    /// Metric rules inserted (`G-29`).
    metric_added: usize,
    /// Rules whose credential arrived redacted and was dropped.
    needs_credential: Vec<String>,
    /// Rules whose webhook address arrived redacted; imported switched off.
    needs_address: Vec<String>,
    /// Entries that could not be used, with the reason.
    rejected: Vec<String>,
}

/// Maximum accepted byte length of a pasted rule-set JSON document.
/// 512 KiB comfortably accommodates hundreds of hand-edited rules while
/// rejecting oversized inputs before JSON deserialization.
const MAX_IMPORT_JSON_BYTES: usize = 512 * 1024;

/// Maximum combined number of detection and metric rules accepted in a single
/// import request.
const MAX_IMPORT_RULES: usize = 500;

/// Decide what an import would do, without touching the database.
///
/// Separated from the handler so the partial-success behaviour — some rules in,
/// some rejected, some needing their credential re-entered — is assertable
/// without a request.
fn plan_import(
    json: &str,
) -> Result<
    (
        Vec<Imported>,
        Vec<birdnet_db::metric_rules::NewMetricRule>,
        ImportOutcome,
    ),
    String,
> {
    if json.len() > MAX_IMPORT_JSON_BYTES {
        return Err(format!(
            "rule set exceeds the {} KiB import size limit",
            MAX_IMPORT_JSON_BYTES / 1024
        ));
    }
    let set: RuleSet = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if set.version > EXPORT_VERSION {
        return Err(format!(
            "this rule set is version {} but this station understands up to {EXPORT_VERSION}",
            set.version
        ));
    }
    let total_rules = set.rules.len().saturating_add(set.metric_rules.len());
    if total_rules > MAX_IMPORT_RULES {
        return Err(format!(
            "rule set contains {total_rules} rules, exceeding the maximum of {MAX_IMPORT_RULES} per import"
        ));
    }

    let mut ready = Vec::new();
    let mut metric_ready = Vec::new();
    let mut outcome = ImportOutcome {
        added: 0,
        metric_added: 0,
        needs_credential: Vec::new(),
        needs_address: Vec::new(),
        rejected: Vec::new(),
    };
    for entry in &set.rules {
        match from_export(entry) {
            Ok(imported) => {
                if imported.credential_was_redacted {
                    outcome.needs_credential.push(imported.rule.name.clone());
                }
                if imported.url_was_redacted {
                    outcome.needs_address.push(imported.rule.name.clone());
                }
                ready.push(imported);
            }
            // One unusable entry must not discard the rest: an operator
            // hand-edits these files, and losing nine good rules to one typo
            // is a worse outcome than importing nine and naming the tenth.
            Err(e) => outcome.rejected.push(e.to_string()),
        }
    }
    for entry in &set.metric_rules {
        // Same partial-success rule as above: one unusable metric rule must
        // not cost the operator the rest of the file.
        match birdnet_db::metric_rules::from_export(entry) {
            Ok(rule) => metric_ready.push(rule),
            Err(e) => outcome.rejected.push(e.to_string()),
        }
    }
    outcome.added = ready.len();
    outcome.metric_added = metric_ready.len();
    Ok((ready, metric_ready, outcome))
}

/// `POST /admin/rules/import` — add the rules in a pasted rule set.
///
/// Adds rather than replaces: an import that silently deleted the operator's
/// existing rules would be unrecoverable from the same screen.
async fn import_rules(
    State(state): State<AppState>,
    request_user: RequestUser,
    HtmxForm(form): HtmxForm<ImportForm>,
) -> Result<Html<String>, StatusCode> {
    let (ready, metric_ready, outcome) = match plan_import(&form.rules_json) {
        Ok(v) => v,
        Err(e) => {
            return Ok(Html(format!(
                "<div class=\"rule-error\">Could not read that rule set: {}</div>",
                escape_html(&e)
            )));
        }
    };

    let (inserted, metric_inserted) = tokio::task::spawn_blocking(move || {
        let (inserted, metric_inserted) = state.with_db(|conn| {
            let mut n = 0;
            for i in &ready {
                if insert_rule(conn, &i.rule).is_ok() {
                    n += 1;
                }
            }
            let mut m = 0;
            for rule in &metric_ready {
                if birdnet_db::metric_rules::insert(conn, rule).is_ok() {
                    m += 1;
                }
            }
            (n, m)
        });
        // The count, because an import is a bulk change: one row saying "12
        // rules arrived" beats twelve rows and is what an operator compares
        // against the file they pasted. In this closure, with the write, so a
        // client that hangs up cannot leave the rules in and the row out.
        if inserted > 0 || metric_inserted > 0 {
            crate::audit::audit(
                &state,
                Some(&request_user),
                "rule.import",
                None,
                Some(&format!(
                    "inserted={inserted} metric_inserted={metric_inserted}"
                )),
            );
        }
        (inserted, metric_inserted)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Html(render_import_outcome(
        inserted,
        metric_inserted,
        &outcome,
    )))
}

/// Render what an import did.
fn render_import_outcome(
    inserted: usize,
    metric_inserted: usize,
    outcome: &ImportOutcome,
) -> String {
    let mut html = if metric_inserted > 0 {
        format!(
            "<div class=\"rule-success\">Imported {inserted} detection rule(s) and \
             {metric_inserted} metric rule(s).</div>"
        )
    } else {
        format!("<div class=\"rule-success\">Imported {inserted} rule(s).</div>")
    };
    if !outcome.needs_address.is_empty() {
        let names = outcome
            .needs_address
            .iter()
            .map(|n| escape_html(n))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(
            html,
            "<div class=\"rule-error\">These were exported with their webhook address \
             redacted and were imported switched off. Enter the address and turn them \
             on: {names}</div>"
        );
    }
    if !outcome.needs_credential.is_empty() {
        let names = outcome
            .needs_credential
            .iter()
            .map(|n| escape_html(n))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(
            html,
            "<div class=\"rule-error\">These were exported with credentials \
             redacted and will fire unauthenticated until you re-enter one: {names}</div>"
        );
    }
    for reason in &outcome.rejected {
        let _ = write!(
            html,
            "<div class=\"rule-error\">Skipped: {}</div>",
            escape_html(reason)
        );
    }
    let _ = write!(
        html,
        "<div hx-get=\"/admin/rules/list\" hx-trigger=\"load\" \
         hx-target=\"#rules-table-container\" hx-swap=\"innerHTML\"></div>"
    );
    html
}

// ---------------------------------------------------------------------------
// Form input
// ---------------------------------------------------------------------------

/// Form data for creating an alert rule.
///
/// `confidence_min`/`confidence_max` are received as strings so the
/// handler can accept both `.` and `,` decimal separators (EU
/// operators) via `birdnet_core::config::locale::parse_decimal`.
/// Receiving them as `f64` here would let serde's default parser
/// reject any comma value with a 422.
#[derive(Deserialize)]
struct RuleForm {
    name: String,
    species_pattern: Option<String>,
    confidence_min: Option<String>,
    confidence_max: Option<String>,
    /// Read as text: a browser sends a blank number field as `hour_start=`,
    /// which serde refuses for an integer (a 422 that htmx never shows). See
    /// [`hour_window_from_form`].
    hour_start: Option<String>,
    /// As `hour_start`.
    hour_end: Option<String>,
    days_of_week: Option<String>,
    action_type: String,
    action_webhook_url: Option<String>,
    action_webhook_method: Option<String>,
    action_webhook_body: Option<String>,
    /// `""` / `bearer` / `basic` / `header`.
    action_webhook_auth_kind: Option<String>,
    /// The credential: a token, `user:password`, or a header value.
    action_webhook_auth_value: Option<String>,
    /// Header name, for `action_webhook_auth_kind = "header"`.
    action_webhook_header_name: Option<String>,
    /// How long a webhook rule stays quiet for a species after it has posted
    /// for it, in whole minutes. See [`cooldown_secs_from_form`].
    cooldown_minutes: Option<String>,
}

/// The seconds in a minute, which is the unit the form asks in. The database
/// layer's two limits are whole numbers of minutes, so nothing is rounded on
/// the way in or out.
const SECS_PER_MINUTE: u32 = 60;

const _: () = assert!(
    DEFAULT_COOLDOWN_SECS.is_multiple_of(SECS_PER_MINUTE)
        && MAX_COOLDOWN_SECS.is_multiple_of(SECS_PER_MINUTE),
    "the form asks in whole minutes; a limit that is not one cannot be shown or typed"
);

/// The form's default, in minutes (what the field is pre-filled with).
const DEFAULT_COOLDOWN_MINUTES: u32 = DEFAULT_COOLDOWN_SECS / SECS_PER_MINUTE;

/// The form's longest cooldown, in minutes.
const MAX_COOLDOWN_MINUTES: u32 = MAX_COOLDOWN_SECS / SECS_PER_MINUTE;

/// The cooldown, in seconds, a webhook rule is created with, from what the
/// form said.
///
/// # Why this is strict
///
/// The database layer clamps (`insert_rule` caps at [`MAX_COOLDOWN_SECS`]),
/// which is right for an import and wrong for a person: someone who types
/// `100000` meaning a hundred minutes and is silently given a week has been
/// told their rule is in force when it is not the rule they wrote. A value that
/// is not a whole number of minutes from `0` to [`MAX_COOLDOWN_MINUTES`] is
/// refused, with the range in the message, and nothing is created.
///
/// * **Absent** — the request has no such field (a script, or a tab opened
///   before this field existed): [`DEFAULT_COOLDOWN_SECS`], the protective
///   default the form itself pre-fills, not `0`.
/// * **Blank** — the field was cleared: refused. "Nothing" has two readings
///   (the default, or none), and choosing one for the person is the silent
///   guess this exists to avoid.
/// * **`0`** — a real answer: every matching detection posts.
fn cooldown_secs_from_form(raw: Option<&str>) -> Result<u32, String> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_COOLDOWN_SECS);
    };
    let raw = raw.trim();
    let refusal = || {
        format!(
            "The cooldown must be a whole number of minutes from 0 to {MAX_COOLDOWN_MINUTES} \
             (0 posts for every matching detection; {MAX_COOLDOWN_MINUTES} is seven days). \
             You entered \u{201c}{raw}\u{201d}."
        )
    };
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(refusal());
    }
    match raw.parse::<u32>() {
        Ok(minutes) if minutes <= MAX_COOLDOWN_MINUTES => Ok(minutes * SECS_PER_MINUTE),
        _ => Err(refusal()),
    }
}

/// A cooldown in the unit that reads best: `90 s`, `5 min`, `2 h`.
///
/// Whole units only, so what is shown is exactly what is stored; a value that
/// is not a whole minute (an imported `90`) is shown in seconds rather than
/// rounded.
fn format_cooldown(secs: u32) -> String {
    if secs != 0 && secs.is_multiple_of(3600) {
        format!("{} h", secs / 3600)
    } else if secs != 0 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// Build the optional credential from the three form fields.
///
/// Returns `None` when no scheme is chosen or the credential is blank, so a
/// half-filled form produces an unauthenticated rule rather than a request
/// with an empty `Authorization` header — which some servers reject outright
/// and others treat as a failed login attempt.
fn webhook_auth_from_form(
    kind: Option<&str>,
    value: Option<&str>,
    header_name: Option<&str>,
) -> Option<WebhookAuth> {
    let value = value.map(str::trim).filter(|v| !v.is_empty())?;
    match kind.map_or_default(str::trim) {
        "bearer" => Some(WebhookAuth::Bearer(value.to_string())),
        "basic" => {
            let (user, password) = value.split_once(':')?;
            Some(WebhookAuth::Basic {
                user: user.to_string(),
                password: password.to_string(),
            })
        }
        "header" => Some(WebhookAuth::Header {
            name: header_name
                .map(str::trim)
                .filter(|n| !n.is_empty())?
                .to_string(),
            value: value.to_string(),
        }),
        _ => None,
    }
}

/// One end of the hour window, from what the form said.
///
/// Absent or blank is `None` ("any hour": the label says so). A whole number
/// from 0 to 23 is `Some`. Anything else is refused with the field named,
/// because the alternative is a rule that quietly covers different hours from
/// the ones typed.
fn hour_from_form(label: &str, raw: Option<&str>) -> Result<Option<u8>, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if raw.bytes().all(|b| b.is_ascii_digit())
        && let Ok(hour) = raw.parse::<u8>()
        && hour <= 23
    {
        return Ok(Some(hour));
    }
    Err(format!(
        "{label} must be a whole hour from 0 to 23, or left blank for any. You entered \u{201c}{raw}\u{201d}."
    ))
}

/// The hour window, from both fields. The matcher applies a window only when
/// it has both ends, so one end alone would be a rule that fires at every
/// hour while the page shows a window; that is refused.
fn hour_window_from_form(
    start: Option<&str>,
    end: Option<&str>,
) -> Result<(Option<u8>, Option<u8>), String> {
    let start = hour_from_form("Hour Start", start)?;
    let end = hour_from_form("Hour End", end)?;
    if start.is_some() != end.is_some() {
        return Err(
            "Hour Start and Hour End go together: fill in both for a window, or leave both blank \
             for any hour."
                .to_owned(),
        );
    }
    Ok((start, end))
}

/// A confidence bound, from what the form said.
///
/// Absent or blank is `default`; a number (`.` or `,` as the decimal mark) from
/// 0 to 1 is itself; anything else is refused with the field named. It used to
/// fall back to `default` for text and clamp a number out of range, so `70`
/// typed for 0.70 became a rule that matched only a perfect score.
fn confidence_from_form(label: &str, raw: Option<&str>, default: f64) -> Result<f64, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default);
    };
    match birdnet_core::config::locale::parse_decimal(raw) {
        Ok(v) if (0.0..=1.0).contains(&v) => Ok(v),
        _ => Err(format!(
            "{label} must be a number from 0.0 to 1.0 (for example 0.70). You entered \u{201c}{raw}\u{201d}."
        )),
    }
}

/// A day list: `1`..`7` (Monday to Sunday) separated by commas.
fn days_from_form(raw: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let raw = raw.trim().to_owned();
    if raw
        .split(',')
        .all(|d| matches!(d.trim(), "1" | "2" | "3" | "4" | "5" | "6" | "7"))
    {
        Ok(Some(raw))
    } else {
        Err(format!(
            "Days of Week must be numbers from 1 (Monday) to 7 (Sunday) separated by commas, \
             for example 1,2,3,4,5. You entered \u{201c}{raw}\u{201d}."
        ))
    }
}

// ---------------------------------------------------------------------------
// Test
// ---------------------------------------------------------------------------

/// The sample detection a rule test fires with.
///
/// Named so it is unmistakable in whatever the webhook lands in: an operator
/// testing a rule that posts to a shared channel should not have to wonder
/// whether a bird was really heard.
const TEST_SPECIES: &str = "Test Detection (not a real bird)";

/// Scientific name for the sample detection.
const TEST_SCI_NAME: &str = "Testus testus";

/// Confidence used for the sample detection.
const TEST_CONFIDENCE: f64 = 0.99;

/// What testing a rule did, separated from the handler so the non-network
/// branches are assertable without a request.
#[derive(PartialEq, Eq)]
enum TestPlan {
    /// A webhook to fire, with its rendered body.
    Fire {
        /// Target URL.
        url: String,
        /// HTTP method.
        method: String,
        /// Rendered body, if the rule has a template.
        body: Option<String>,
    },
    /// Nothing to send: the action has no outbound side.
    NothingToSend(&'static str),
}

impl std::fmt::Debug for TestPlan {
    /// Hand-written because the URL is the rule's webhook, which commonly
    /// carries its token in the path.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fire { url, method, body } => f
                .debug_struct("Fire")
                .field("url", &birdnet_core::config::redact::redact_value(url))
                .field("method", method)
                .field("body", body)
                .finish(),
            Self::NothingToSend(why) => f.debug_tuple("NothingToSend").field(why).finish(),
        }
    }
}

/// Work out what testing `action` would send.
fn plan_test(action: &AlertAction) -> TestPlan {
    match action {
        AlertAction::Webhook {
            url,
            method,
            body_template,
            ..
        } => TestPlan::Fire {
            url: url.clone(),
            method: method.clone(),
            body: body_template.as_deref().map(|t| {
                birdnet_db::alert_rules::render_webhook_body(
                    t,
                    TEST_SPECIES,
                    TEST_SCI_NAME,
                    TEST_CONFIDENCE,
                    "2026-01-01",
                    "12:00:00",
                )
            }),
        },
        AlertAction::Log => TestPlan::NothingToSend(
            "This rule writes a log entry. There is nothing to send, so nothing to test.",
        ),
        AlertAction::Suppress => TestPlan::NothingToSend(
            "This rule suppresses other notifications. There is nothing to send, so nothing to test.",
        ),
    }
}

/// `POST /admin/rules/{id}/test` — fire this rule's action once, now.
///
/// The point is to find out an endpoint is wrong at the moment the rule is
/// written, rather than the first time an owl calls at 3 a.m. and the request
/// fails into a log nobody is reading.
async fn test_rule(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Html<String>, StatusCode> {
    let read = tokio::task::spawn_blocking(move || {
        state.with_read_db(|conn| birdnet_db::alert_rules::get_rule(conn, id))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let rule = match read {
        Ok(Some(rule)) => rule,
        // The rule was deleted in another tab or by another person, and this page is
        // stale. A 404 here would swap nothing (htmx discards a 4xx body), so the
        // button would do nothing at all; say what happened in the result slot.
        Ok(None) => {
            return Ok(Html(
                "<div class=\"rule-error\">That rule no longer exists, so there is nothing to \
                 test. Reload the page to see the current list.</div>"
                    .to_owned(),
            ));
        }
        // htmx swaps no 4xx/5xx body, and 404 would say the rule is gone: a
        // read that failed is answered in the result slot, where the test's
        // outcome is read.
        Err(e) => {
            tracing::warn!(error = %e, rule = id, "rule test: the rule could not be read");
            return Ok(Html(
                "<div class=\"rule-error\">The rule could not be read, so it was not tested. \
                 This is a fault in the station, not in the rule.</div>"
                    .to_owned(),
            ));
        }
    };

    let message = match plan_test(&rule.action) {
        TestPlan::NothingToSend(msg) => {
            format!("<div class=\"rule-success\">{}</div>", escape_html(msg))
        }
        TestPlan::Fire { url, method, body } => {
            let auth = match &rule.action {
                AlertAction::Webhook { auth, .. } => auth.clone(),
                _ => None,
            };
            // The response is rendered into the admin page, so it must not
            // carry the URL: the path of a webhook URL is routinely the
            // credential, and this page can be screen-shared.
            let target = escape_html(&birdnet_integrations::webhook::redact_url(&url));
            match birdnet_integrations::webhook::dispatch_webhook(
                &url,
                &method,
                body.as_deref(),
                auth.as_ref(),
            )
            .await
            {
                Ok(status) if (200..300).contains(&status) => format!(
                    "<div class=\"rule-success\">{target} answered HTTP {status}. \
                     Look for a test detection at the other end.</div>"
                ),
                Ok(status) => format!(
                    "<div class=\"rule-error\">{target} answered HTTP {status}. \
                     The request arrived and was refused.</div>"
                ),
                Err(e) => format!(
                    "<div class=\"rule-error\">Could not reach {target}: {}</div>",
                    escape_html(&e.to_string())
                ),
            }
        }
    };

    Ok(Html(message))
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// The standalone `/admin/rules` page GET folded into the Station **Alerts**
/// tab; its old URL permanently redirects there. The rule create/toggle/delete
/// endpoints (including `POST /admin/rules`) keep their `/admin/rules...` paths.
async fn rules_page() -> axum::response::Redirect {
    axum::response::Redirect::permanent("/station/alerts#rules")
}

/// An unreadable rule list is not an empty one: "No alert rules defined. Create
/// one above." invites the operator to build again the rules that are there.
async fn rules_list_partial(State(state): State<AppState>) -> axum::response::Response {
    use axum::response::IntoResponse as _;

    match state
        .run_blocking(|state| state.with_read_db(list_rules))
        .await
    {
        Ok(rules) => Html(render_rules_table(&rules)).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "alert rules could not be read");
            crate::routes::pages::error_states::failed_partial("your alert rules").into_response()
        }
    }
}

/// A rule that could not be created says so in a toast; see
/// [`delete_rule_handler`] for why not a `4xx`/`5xx`.
async fn create_rule(
    State(state): State<AppState>,
    request_user: RequestUser,
    HtmxForm(form): HtmxForm<RuleForm>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    // Normalise empty strings to None
    let species_pattern = form
        .species_pattern
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string());

    let refused = |why: String| {
        crate::routes::pages::toast::not_applied(&Toast::error(format!(
            "{why} The rule was not created."
        )))
    };
    let days_of_week = match days_from_form(form.days_of_week) {
        Ok(d) => d,
        Err(why) => return refused(why),
    };
    let (hour_start, hour_end) =
        match hour_window_from_form(form.hour_start.as_deref(), form.hour_end.as_deref()) {
            Ok(w) => w,
            Err(why) => return refused(why),
        };
    let confidence_min =
        match confidence_from_form("Min Confidence", form.confidence_min.as_deref(), 0.0) {
            Ok(v) => v,
            Err(why) => return refused(why),
        };
    let confidence_max =
        match confidence_from_form("Max Confidence", form.confidence_max.as_deref(), 1.0) {
            Ok(v) => v,
            Err(why) => return refused(why),
        };
    if confidence_min > confidence_max {
        return refused(format!(
            "Min Confidence ({confidence_min}) is above Max Confidence ({confidence_max}), so \
             no detection could match."
        ));
    }

    // Only a webhook rule has a cooldown to give: the daemon ignores it on a
    // `log` or `suppress` rule (a suppress rule that stopped suppressing after
    // its first match would let every later notification through). The field is
    // inside the webhook-only part of the form, so a browser still submits it
    // for the other two, hidden — it is not read, and so not validated, there.
    let mut cooldown_secs = 0;
    let action = match form.action_type.as_str() {
        "webhook" => {
            let Some(url) = form.action_webhook_url.filter(|s| !s.trim().is_empty()) else {
                return crate::routes::pages::toast::not_applied(&Toast::error(
                    "A webhook rule needs a URL to send to. The rule was not created.",
                ));
            };
            cooldown_secs = match cooldown_secs_from_form(form.cooldown_minutes.as_deref()) {
                Ok(secs) => secs,
                Err(why) => {
                    return crate::routes::pages::toast::not_applied(&Toast::error(format!(
                        "{why} The rule was not created."
                    )));
                }
            };
            AlertAction::Webhook {
                url: url.trim().to_string(),
                method: form
                    .action_webhook_method
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "POST".into()),
                body_template: form.action_webhook_body.filter(|s| !s.trim().is_empty()),
                auth: webhook_auth_from_form(
                    form.action_webhook_auth_kind.as_deref(),
                    form.action_webhook_auth_value.as_deref(),
                    form.action_webhook_header_name.as_deref(),
                ),
            }
        }
        "suppress" => AlertAction::Suppress,
        _ => AlertAction::Log,
    };

    let rule_name = form.name.trim().to_string();
    let new_rule = NewAlertRule {
        name: rule_name.clone(),
        enabled: true,
        species_pattern,
        confidence_min,
        confidence_max,
        hour_start,
        hour_end,
        days_of_week,
        cooldown_secs,
        action,
    };

    let audited_name = rule_name.clone();
    let inserted = tokio::task::spawn_blocking(move || {
        let inserted = state.with_db(|conn| insert_rule(conn, &new_rule));
        // A rule can suppress detections or POST to a webhook, so "who added
        // the one that has been swallowing owls since March?" is an audit
        // question. Written with the rule, so neither outlives the other.
        if inserted.is_ok() {
            crate::audit::audit(
                &state,
                Some(&request_user),
                "rule.create",
                Some(&audited_name),
                None,
            );
        }
        inserted
    })
    .await;
    if !matches!(inserted, Ok(Ok(_))) {
        tracing::warn!(rule = %rule_name, "alert rule not created");
        return crate::routes::pages::toast::not_applied(&Toast::error(format!(
            "The rule '{rule_name}' was not created: the database refused the write."
        )));
    }

    // Return a success message and a loader that re-fetches the rule list.
    let body = Html(format!(
        "<div class=\"rule-success\">Rule created successfully.</div>\
         <div hx-get=\"/admin/rules/list\" hx-trigger=\"load\" hx-target=\"{}\" hx-swap=\"innerHTML\"></div>",
        "#rules-table-container"
    ));
    // O-18: toast the success outcome via OOB.
    toast::with(body, Toast::success(format!("Rule '{rule_name}' enabled."))).into_response()
}

/// A failure here answers 200 with a toast rather than a 5xx.
///
/// htmx 2.0.11 ships `{code:"[45]..", swap:false, error:true}`, so a 5xx body is
/// discarded, and `layout.html`'s `htmx:responseError` fallback is gated on
/// `cfg.verb === 'get'`. Between them, a delete that failed removed nothing,
/// said nothing, and left the operator looking at a row that is still there
/// with no way to tell whether the click registered. The success path already
/// speaks through a toast; the failure path now uses the same channel.
async fn delete_rule_handler(
    State(state): State<AppState>,
    request_user: RequestUser,
    Path(id): Path<i64>,
) -> Result<Html<String>, StatusCode> {
    let deleted = tokio::task::spawn_blocking(move || {
        let deleted = state.with_db(|conn| delete_rule(conn, id));
        if deleted.is_ok() {
            crate::audit::audit(
                &state,
                Some(&request_user),
                "rule.delete",
                Some(&format!("rule:{id}")),
                None,
            );
        }
        deleted
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r.map_err(|e| e.to_string()));
    if let Err(e) = deleted {
        tracing::error!(error = %e, rule = id, "delete_rule failed");
        return Ok(toast::oob_only(Toast::error(
            "That rule could not be deleted — nothing was changed.",
        )));
    }

    // O-18: HTMX removes the row via outerHTML swap (response body is empty
    // after OOB extraction); the OOB toast confirms the action separately.
    Ok(toast::oob_only(Toast::success("Rule deleted.")))
}

async fn toggle_rule_handler(
    State(state): State<AppState>,
    request_user: RequestUser,
    Path(id): Path<i64>,
) -> Result<Html<String>, StatusCode> {
    // Same reasoning as `delete_rule_handler`: a 5xx here is invisible.
    let toggled = tokio::task::spawn_blocking(move || {
        let toggled = state.with_db(|conn| toggle_rule(conn, id));
        if let Ok(new_state) = &toggled {
            // The new state is the content: a rule silently disabled in
            // October explains an empty November.
            let enabled = new_state.unwrap_or(false);
            crate::audit::audit(
                &state,
                Some(&request_user),
                "rule.toggle",
                Some(&format!("rule:{id}")),
                Some(if enabled { "enabled" } else { "disabled" }),
            );
        }
        toggled
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|r| r.map_err(|e| e.to_string()));
    let new_state = match toggled {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, rule = id, "toggle_rule failed");
            return Ok(toast::oob_only(Toast::error(
                "That rule could not be changed — it is still as it was.",
            )));
        }
    };

    let enabled = new_state.unwrap_or(false);
    let label = if enabled { "Enabled" } else { "Disabled" };
    let cls = if enabled { "on" } else { "off" };
    let body = Html(format!(
        r#"<span class="toggle-state {cls}">{label}</span>"#
    ));
    // O-18: toast the new enabled/disabled state.
    let msg = if enabled {
        "Rule enabled."
    } else {
        "Rule disabled."
    };
    Ok(toast::with(body, Toast::success(msg)))
}

// ---------------------------------------------------------------------------
// Metric rules (G-29)
// ---------------------------------------------------------------------------

/// The create form for a rule on one of the station's own measurements.
#[derive(Debug, serde::Deserialize)]
struct MetricRuleForm {
    /// What the operator called it; becomes the alert title.
    name: String,
    /// The metric's stored key.
    metric: String,
    /// `above` or `below`.
    comparison: String,
    /// The threshold, as typed.
    threshold: String,
}

/// As [`rules_list_partial`], for the rules on the station's own measurements.
async fn metric_rules_list_partial(State(state): State<AppState>) -> axum::response::Response {
    use axum::response::IntoResponse as _;

    match state
        .run_blocking(|state| state.with_read_db(birdnet_db::metric_rules::list))
        .await
    {
        Ok(rules) => Html(render_metric_rules_table(&rules)).into_response(),
        Err(e) => {
            tracing::warn!(error = %e, "metric rules could not be read");
            crate::routes::pages::error_states::failed_partial("your measurement rules")
                .into_response()
        }
    }
}

async fn create_metric_rule(
    State(state): State<AppState>,
    request_user: RequestUser,
    HtmxForm(form): HtmxForm<MetricRuleForm>,
) -> Html<String> {
    use birdnet_db::metric_rules::{Comparison, Metric, NewMetricRule};

    // Each of these is a select or a typed number that the browser has already
    // constrained, so a rejection here means a hand-made request or a stale
    // page — worth a message rather than a 500, because the operator can see
    // which field it was.
    let Some(metric) = Metric::parse(form.metric.trim()) else {
        return metric_form_problem("that is not a measurement this station takes");
    };
    let Some(comparison) = Comparison::parse(form.comparison.trim()) else {
        return metric_form_problem("choose whether to alert above or below the threshold");
    };
    let Ok(threshold) = form.threshold.trim().replace(',', ".").parse::<f64>() else {
        return metric_form_problem("the threshold is not a number");
    };

    let rule = NewMetricRule {
        name: form.name.trim().to_owned(),
        enabled: true,
        metric,
        comparison,
        threshold,
    };
    if let Err(e) = rule.validate() {
        return metric_form_problem(&e.to_string());
    }

    let name = rule.name.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let stored = state.with_db(|conn| birdnet_db::metric_rules::insert(conn, &rule));
        // A rule that alerts on the station's own health is one an operator
        // will later ask "who set this, and when" about — the same question
        // the detection rules are audited for.
        if stored.is_ok() {
            crate::audit::audit(
                &state,
                Some(&request_user),
                "rule.create",
                Some(&rule.name),
                Some("kind=metric"),
            );
        }
        stored
    })
    .await;
    match stored {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return metric_form_problem(&e.to_string()),
        Err(_) => return metric_form_problem("could not store the rule"),
    }

    let body = Html(String::from(
        "<div class=\"rule-success\">Rule created.</div>\
         <div hx-get=\"/admin/metric-rules/list\" hx-trigger=\"load\" \
          hx-target=\"#metric-rules-table-container\" hx-swap=\"innerHTML\"></div>",
    ));
    toast::with(body, Toast::success(format!("Rule '{name}' enabled.")))
}

/// A rejected submission, shown in the form rather than as a status code.
fn metric_form_problem(message: &str) -> Html<String> {
    Html(format!(
        "<div class=\"rule-error\">{}</div>",
        escape_html(message)
    ))
}

async fn delete_metric_rule_handler(
    State(state): State<AppState>,
    request_user: RequestUser,
    Path(id): Path<i64>,
) -> Html<String> {
    let _removed = tokio::task::spawn_blocking(move || {
        let removed = state.with_db(|conn| birdnet_db::metric_rules::delete(conn, id));
        if matches!(removed, Ok(true)) {
            crate::audit::audit(
                &state,
                Some(&request_user),
                "rule.delete",
                Some(&id.to_string()),
                Some("kind=metric"),
            );
        }
        removed
    })
    .await;
    let body = Html(String::from(
        "<div hx-get=\"/admin/metric-rules/list\" hx-trigger=\"load\" \
          hx-target=\"#metric-rules-table-container\" hx-swap=\"innerHTML\"></div>",
    ));
    toast::with(body, Toast::success("Rule removed."))
}

async fn toggle_metric_rule_handler(
    State(state): State<AppState>,
    request_user: RequestUser,
    Path(id): Path<i64>,
) -> Html<String> {
    let now = tokio::task::spawn_blocking(move || {
        let now = state.with_db(|conn| birdnet_db::metric_rules::toggle(conn, id));
        if let Ok(Some(enabled)) = now {
            crate::audit::audit(
                &state,
                Some(&request_user),
                "rule.toggle",
                Some(&id.to_string()),
                Some(if enabled {
                    "kind=metric enabled"
                } else {
                    "kind=metric disabled"
                }),
            );
        }
        now
    })
    .await;
    let enabled = matches!(now, Ok(Ok(Some(true))));
    let body = Html(String::from(
        "<div hx-get=\"/admin/metric-rules/list\" hx-trigger=\"load\" \
          hx-target=\"#metric-rules-table-container\" hx-swap=\"innerHTML\"></div>",
    ));
    toast::with(
        body,
        Toast::success(if enabled {
            "Rule enabled."
        } else {
            "Rule disabled."
        }),
    )
}

/// The stored metric rules, as a table.
fn render_metric_rules_table(rules: &[birdnet_db::metric_rules::MetricRule]) -> String {
    use std::fmt::Write as _;

    if rules.is_empty() {
        return r#"<p class="tbl-empty">
            No rules on the station's own measurements yet. The built-in conditions still
            apply — these are for thresholds particular to where this station is.
        </p>"#
            .to_owned();
    }

    let mut html = String::with_capacity(1024);
    html.push_str(
        "<table class=\"tbl\"><thead><tr>\
         <th>Name</th><th>Watches</th><th>Alerts when</th><th>State</th><th></th>\
         </tr></thead><tbody>",
    );
    for r in rules {
        let unit = r.metric.unit();
        let threshold = if (r.threshold.fract()).abs() < f64::EPSILON {
            format!("{:.0}", r.threshold)
        } else {
            format!("{:.1}", r.threshold)
        };
        let _ = write!(
            html,
            "<tr><td>{name}</td><td>{metric}</td><td>{cmp} {threshold}{unit}</td>\
             <td>{state}</td><td>\
             <button class=\"btn btn-sm\" hx-post=\"/admin/metric-rules/{id}/toggle\" \
              hx-target=\"#metric-form-result\" hx-swap=\"innerHTML\">{toggle}</button> \
             <button class=\"btn btn-sm btn-danger\" hx-delete=\"/admin/metric-rules/{id}\" \
              hx-target=\"#metric-form-result\" hx-swap=\"innerHTML\" \
              hx-confirm=\"Remove this rule?\">Remove</button>\
             </td></tr>",
            name = escape_html(&r.name),
            metric = escape_html(r.metric.label()),
            cmp = escape_html(r.comparison.describe()),
            threshold = escape_html(&threshold),
            unit = escape_html(unit),
            state = if r.enabled { "enabled" } else { "disabled" },
            id = r.id,
            toggle = if r.enabled { "Disable" } else { "Enable" },
        );
    }
    html.push_str("</tbody></table>");
    html
}

// ---------------------------------------------------------------------------
// HTML rendering
// ---------------------------------------------------------------------------

/// Page-specific body (scoped `<style>` + content).
///
/// Kept separate from the shared shell so the inline-style guard checks the
/// page's own markup; the `.container` / bare `nav` rules are dropped since the
/// shell owns layout + nav. Shared with the Station **Alerts** tab
/// (`crate::routes::pages::homes::station_tabs`), which renders it in the main
/// shell — the rule list HTMX-loads from `/admin/rules/list` either way.
/// The page's scoped stylesheet.
///
/// Split out of [`rules_body`] because that function had grown past the length
/// the workspace's lints allow — and because a stylesheet and a form are two
/// things, which is the same reason the settings page keeps its own CSS in a
/// `const`. (A `<style>` block carries no CSP nonce burden; the inline-style
/// guard forbids `style="` attributes, not stylesheets.)
static RULES_CSS: crate::seal::Sealed = crate::seal::Sealed::new(
    r"<style>
      .ar-title { font-size:1.5rem; font-weight:700; color:var(--fg); margin-bottom:.25rem; }
      .subtitle { color:var(--fg-4); font-size:.875rem; margin-bottom:2rem; }
      .card { background:var(--surface); border:1px solid var(--border); border-radius:.75rem; padding:1.5rem; margin-bottom:1.5rem; }
      .card h2 { font-size:1.1rem; color:var(--moss-ink); margin:0 0 1rem; }
      :where(.ar-scope) label { display:block; font-size:.8rem; color:var(--fg-3); margin-bottom:.25rem; margin-top:.75rem; }
      :where(.ar-scope) label:first-of-type { margin-top:0; }
      :where(.ar-scope) :is(input,select,textarea) { width:100%; background:var(--bg); border:1px solid var(--border); border-radius:.375rem;
                               color:var(--fg); padding:.5rem .75rem; font-size:.875rem; box-sizing:border-box; }
      :where(.ar-scope) :is(input,select,textarea):focus { outline:none; border-color:var(--moss-ink); }
      .form-grid { display:grid; grid-template-columns:1fr 1fr; gap:1rem; }
      .form-grid-3 { display:grid; grid-template-columns:1fr 1fr 1fr; gap:1rem; }
      .btn { padding:.5rem 1.25rem; border-radius:.375rem; border:none; cursor:pointer; font-weight:600; font-size:.875rem; }
      .btn-primary { background:var(--moss); color:var(--on-moss); }
      .btn-primary:hover { background:var(--moss-ink); }
      .btn-danger { background:var(--rare); color:var(--on-fill); }
      .btn-danger:hover { background:var(--rare); }
      .btn-sm { padding:.25rem .75rem; font-size:.8rem; }
      :where(.ar-scope) table { width:100%; border-collapse:collapse; font-size:.875rem; }
      :where(.ar-scope) th { text-align:left; color:var(--fg-4); font-weight:600; font-size:.75rem; text-transform:uppercase;
             padding:.5rem .75rem; border-bottom:1px solid var(--border); }
      :where(.ar-scope) td { padding:.6rem .75rem; border-bottom:1px solid var(--surface); vertical-align:middle; }
      :where(.ar-scope) tr:hover td { background:var(--surface)55; }
      .badge { display:inline-block; padding:.15rem .5rem; border-radius:.25rem; font-size:.75rem; font-weight:600; }
      .badge-green { background:var(--moss-soft); color:var(--moss-ink); }
      .badge-gray  { background:var(--surface); color:var(--fg-4); border:1px solid var(--border); }
      .badge-blue  { background:var(--surface); color:var(--moss-ink); }
      .badge-red   { background:var(--rare-soft); color:var(--rare); }
      .badge-yellow{ background:var(--dawn-soft); color:var(--dawn-ink); }
      #webhook-fields { display:none; }
      .hint { color:var(--fg-4); font-size:.75rem; margin-top:.25rem; }
      /* O-25 sweep — faithful extraction of this page's inline styles. */
      .form-actions { margin-top:1.25rem; }
      #form-result { margin-top:.75rem; }
      .rule-success { color:var(--moss); padding:.5rem; border-radius:.375rem; background:var(--moss-soft)33; }
      .tbl-loading { color:var(--fg-4); }
      .tbl-empty { color:var(--fg-4); text-align:center; padding:2rem 0; }
      .any { color:var(--fg-4); }
      .url-frag { font-size:.75rem; color:var(--fg-3); }
      .nowrap { white-space:nowrap; }
      .toggle-cell { cursor:pointer; user-select:none; }
      .toggle-state { font-weight:600; }
      .toggle-state.on { color:var(--moss); }
      .toggle-state.off { color:var(--fg-3); }
    </style>",
);

static RULES_SCRIPT: crate::seal::Sealed = crate::seal::Sealed::new(
    r"<script>
  document.getElementById('action_type').addEventListener('change', function() {
    document.getElementById('webhook-fields').style.display = this.value === 'webhook' ? 'block' : 'none';
  });
  // Set from script rather than a `style` attribute: `style-src` carries no
  // 'unsafe-inline', so an inline style would be dropped by CSP and the field
  // would render visible for every scheme. CSSOM assignment is not blocked.
  var authKind = document.getElementById('action_webhook_auth_kind');
  var headerField = document.getElementById('webhook-header-name-field');
  function syncHeaderNameField() {
    headerField.style.display = authKind.value === 'header' ? 'block' : 'none';
  }
  authKind.addEventListener('change', syncHeaderNameField);
  syncHeaderNameField();
</script>",
);

pub(crate) fn rules_body() -> String {
    ["<div class=\"ar-scope\">", RULES_CSS.as_str(), r##"

  <h2 class="ar-title">Alert Rules</h2>
  <p class="subtitle">
    Define conditional actions triggered by detections — webhooks, structured
    logs, or notification suppression.
  </p>

  <!-- Create Rule Form -->
  <div class="card">
    <h2>Create Rule</h2>
    <form hx-post="/admin/rules"
          hx-target="#form-result"
          hx-swap="innerHTML"
          data-reset-on-success>

      <label for="name">Rule Name</label>
      <input id="name" name="name" type="text" placeholder="e.g. Rare owl webhook" required>

      <div class="form-grid">
        <div>
          <label for="species_pattern">Species Pattern (blank = any)</label>
          <input id="species_pattern" name="species_pattern" type="text"
                 placeholder="Barn Owl, Barn*, *Owl, * ">
          <div class="hint">Wildcards: * matches any characters. Case-insensitive.</div>
        </div>
        <div>
          <label for="action_type">Action</label>
          <select id="action_type" name="action_type">
            <option value="log">Write it to the station log</option>
            <option value="webhook">Webhook (HTTP request)</option>
            <option value="suppress">Suppress (block all notifications)</option>
          </select>
        </div>
      </div>

      <div class="form-grid-3">
        <div>
          <label for="confidence_min">Min Confidence (0.0–1.0)</label>
          <input id="confidence_min" name="confidence_min" type="text"
                 inputmode="decimal" pattern="[0-9]*[.,]?[0-9]*" value="0.70">
        </div>
        <div>
          <label for="confidence_max">Max Confidence (0.0–1.0)</label>
          <input id="confidence_max" name="confidence_max" type="text"
                 inputmode="decimal" pattern="[0-9]*[.,]?[0-9]*" value="1.00">
        </div>
        <div>
          <label for="days_of_week">Days of Week (blank = any)</label>
          <input id="days_of_week" name="days_of_week" type="text"
                 placeholder="1,2,3,4,5  (1=Mon…7=Sun)">
        </div>
      </div>

      <div class="form-grid">
        <div>
          <label for="hour_start">Hour Start (0–23, blank = any)</label>
          <input id="hour_start" name="hour_start" type="number" min="0" max="23" placeholder="e.g. 5">
        </div>
        <div>
          <label for="hour_end">Hour End (0–23, blank = any)</label>
          <input id="hour_end" name="hour_end" type="number" min="0" max="23" placeholder="e.g. 9">
        </div>
      </div>

      <div id="webhook-fields">
        <label for="action_webhook_url">Webhook URL</label>
        <input id="action_webhook_url" name="action_webhook_url" type="url"
               placeholder="https://example.com/hook">

        <div class="form-grid">
          <div>
            <label for="action_webhook_method">HTTP Method</label>
            <select id="action_webhook_method" name="action_webhook_method">
              <option value="POST">POST</option>
              <option value="GET">GET</option>
            </select>
          </div>
          <div>
            <label for="action_webhook_body">Body Template (optional)</label>
            <input id="action_webhook_body" name="action_webhook_body" type="text"
                   placeholder='&#123;"bird":"&#123;&#123;species&#125;&#125;"&#125;'>
            <div class="hint">Placeholders: {species}, {sci_name}, {confidence}, {date}, {time}</div>
          </div>
        </div>

        <div class="form-grid">
          <div>
            <label for="action_webhook_auth_kind">Authentication</label>
            <select id="action_webhook_auth_kind" name="action_webhook_auth_kind">
              <option value="">None</option>
              <option value="bearer">Bearer token</option>
              <option value="basic">Basic (user:password)</option>
              <option value="header">Custom header</option>
            </select>
          </div>
          <div>
            <label for="action_webhook_auth_value">Credential</label>
            <input id="action_webhook_auth_value" name="action_webhook_auth_value"
                   type="password" autocomplete="off" spellcheck="false"
                   placeholder="token, or user:password">
            <div class="hint">Stored in this station's database and never shown again.</div>
          </div>
        </div>
        <div id="webhook-header-name-field">
          <label for="action_webhook_header_name">Header Name</label>
          <input id="action_webhook_header_name" name="action_webhook_header_name" type="text"
                 placeholder="X-API-Key">
        </div>

        <label for="cooldown_minutes">Cooldown (minutes, 0 = every match)</label>
        <input id="cooldown_minutes" name="cooldown_minutes" type="text"
               inputmode="numeric" pattern="[0-9]*" value="{COOLDOWN_DEFAULT_MINUTES}"
               placeholder="{COOLDOWN_DEFAULT_MINUTES}" class="bnb-w-num">
        <div class="hint">After this rule posts about a species it stays quiet about that species for this many minutes. A calling owl is heard every few seconds, and without a cooldown the rule posts every time. 0 posts for every matching detection. Up to {COOLDOWN_MAX_MINUTES} (seven days). Applies to webhooks only: Log and Suppress rules act on every match.</div>
      </div>

      <div class="form-actions">
        <button type="submit" class="btn btn-primary">Create Rule</button>
      </div>
      <div id="form-result"></div>
    </form>
  </div>

  <!-- Rules Table -->
  <div class="card">
    <h2>Active Rules</h2>
    <div id="rules-table-container"
         hx-get="/admin/rules/list"
         hx-trigger="load"
         hx-swap="innerHTML">
      <p class="tbl-loading">Loading…</p>
    </div>
    <div id="rule-test-result"></div>
  </div>

  {METRIC_RULES_CARD}
  <!-- Export / import -->
  <div class="card">
    <h2>Move rules between stations</h2>
    <p class="hint">
      The download replaces every credential with <code>***REDACTED***</code>,
      so it is safe to share when asking for help. Use
      <strong>with credentials</strong> only for a backup or when moving to a
      new station — that file is a secret.
    </p>
    <div class="form-actions">
      <a class="btn btn-secondary btn-sm" href="/admin/rules/export"
         download="alert-rules.json">Export rules</a>
      <a class="btn btn-secondary btn-sm" href="/admin/rules/export?secrets=1"
         download="alert-rules-with-credentials.json">Export with credentials</a>
    </div>
    <form hx-post="/admin/rules/import" hx-target="#rule-import-result" hx-swap="innerHTML">
      <label for="rules_json">Paste a rule set to add</label>
      <textarea id="rules_json" name="rules_json" rows="6" spellcheck="false"
                placeholder='&#123;"version":1,"redacted":true,"rules":[…]&#125;'></textarea>
      <div class="hint">Rules are added, never replaced — your existing rules stay.</div>
      <div class="form-actions">
        <button type="submit" class="btn btn-primary">Import rules</button>
      </div>
    </form>
    <div id="rule-import-result"></div>
  </div>
"##,
    RULES_SCRIPT.as_str(),
    "</div>"]
    .concat()
    .replace("{METRIC_RULES_CARD}", &metric_rules_card())
    .replace("{COOLDOWN_DEFAULT_MINUTES}", &DEFAULT_COOLDOWN_MINUTES.to_string())
    .replace("{COOLDOWN_MAX_MINUTES}", &MAX_COOLDOWN_MINUTES.to_string())
}

/// The card for rules on the station's own measurements.
///
/// Its own function rather than more of the page's raw string: `rules_body`
/// was already at the length clippy stops at, and this section is separable —
/// it is a different mechanism from the detection rules above it, sharing the
/// page only because an operator looking for "alerts" should find both in one
/// place.
fn metric_rules_card() -> String {
    METRIC_RULES_CARD.replace("{METRIC_OPTIONS}", &metric_options())
}

/// The card's markup, with the measurement picker left as a placeholder.
const METRIC_RULES_CARD: &str = r##"  <!-- Metric rules (G-29) -->
  <div class="card">
    <h2 id="metric-rules">Alerts on the station itself</h2>
    <p class="hint">
      The rules above watch <b>detections</b>. These watch the <b>station</b> — the
      measurement, not the bird. The station already alerts on a fixed set of conditions
      (disk over 85&nbsp;%, a source flapping, the clock adrift); these are yours, for the
      thresholds that are particular to where this station is. The one that catches a dying
      microphone is usually <i>“detections in the last hour, below what it normally is
      here”</i>.
    </p>
    <p class="hint">
      A rule that trips has to stay tripped for three polls — fifteen minutes — before it
      alerts, and you get a notice when it recovers. That is the same debounce the built-in
      conditions use, so a momentary spike does not wake anybody.
    </p>
    <form hx-post="/admin/metric-rules"
          hx-target="#metric-form-result"
          hx-swap="innerHTML">
      <div class="grid-2">
        <div>
          <label for="metric_name">Name</label>
          <input id="metric_name" name="name" type="text" required maxlength="80"
                 placeholder="Feeder mic has gone quiet">
          <div class="hint">This is what the alert will be titled.</div>
        </div>
        <div>
          <label for="metric_metric">Measurement</label>
          <select id="metric_metric" name="metric" class="bnb-w-select">
{METRIC_OPTIONS}
          </select>
        </div>
      </div>
      <div class="grid-2">
        <div>
          <label for="metric_comparison">Alert when it is</label>
          <select id="metric_comparison" name="comparison" class="bnb-w-select">
            <option value="above">above</option>
            <option value="below">below</option>
          </select>
        </div>
        <div>
          <label for="metric_threshold">Threshold</label>
          <input id="metric_threshold" name="threshold" type="number" step="any" required
                 placeholder="85">
        </div>
      </div>
      <div class="form-actions">
        <button type="submit" class="btn btn-primary">Create Rule</button>
      </div>
      <div id="metric-form-result"></div>
    </form>

    <div id="metric-rules-table-container"
         hx-get="/admin/metric-rules/list"
         hx-trigger="load"
         hx-swap="innerHTML">
      <p class="tbl-loading">Loading…</p>
    </div>
  </div>"##;

/// The measurement picker's options, built from the metric vocabulary rather
/// than written out.
///
/// A metric added to `birdnet_db::metric_rules::Metric` appears here without
/// anyone remembering to add it — and, more to the point, a metric *removed*
/// cannot be left behind as an option that stores a rule nothing evaluates.
fn metric_options() -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(512);
    for m in birdnet_db::metric_rules::Metric::ALL {
        let unit = match m.unit() {
            "" => String::new(),
            u => format!(" ({u})"),
        };
        let _ = writeln!(
            out,
            "            <option value=\"{}\">{}{unit}</option>",
            escape_html(m.key()),
            escape_html(m.label()),
        );
    }
    out
}

/// Shorten a webhook URL for the rules-table badge to at most 30 characters,
/// appending an ellipsis when truncated.
///
/// Truncates by *characters*, not bytes: an operator's webhook URL can contain
/// multibyte UTF-8 (an IRI or a Unicode path), and a `&url[..30]` byte-slice
/// would panic if one straddled byte 30 — which, with `panic = "abort"` in the
/// release profile, crashes the whole process when the admin page renders.
/// Where a webhook goes, without the part that lets anyone else use it.
///
/// The list is readable by viewer accounts, and a webhook URL's credential is
/// usually in the URL itself: `user:pass@` in the authority, the topic of an
/// ntfy URL, the token path of a Discord or Slack hook. The list showed the
/// first 30 characters — `https://ntfy.sh/kxq-secret-top` is most of a topic
/// — while the export was refused to viewers for exactly this reason. Now it
/// shows the scheme and host only, and `/…` when there is more; the full URL
/// stays in the admin-only export.
fn webhook_display(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "…".to_owned();
    };
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host: String = host.chars().take(60).collect();
    let more = if end < rest.len() { "/…" } else { "" };
    format!("{scheme}://{host}{more}")
}

fn render_rules_table(rules: &[birdnet_db::alert_rules::AlertRule]) -> String {
    if rules.is_empty() {
        return r#"<p class="tbl-empty">
            No alert rules defined. Create one above.
        </p>"#
            .to_string();
    }

    let mut html = String::with_capacity(2048);
    html.push_str(
        r"<table>
<thead>
  <tr>
    <th>Name</th>
    <th>Species</th>
    <th>Confidence</th>
    <th>Window</th>
    <th>Action</th>
    <th>Status</th>
    <th>Actions</th>
  </tr>
</thead>
<tbody>",
    );

    for rule in rules {
        let status_badge = if rule.enabled {
            r#"<span class="badge badge-green">Enabled</span>"#
        } else {
            r#"<span class="badge badge-gray">Disabled</span>"#
        };

        let species_display = rule
            .species_pattern
            .as_deref()
            .map_or_else(|| "<em class='any'>any</em>".to_string(), escape_html);

        let conf_display = format!(
            "{:.0}%–{:.0}%",
            rule.confidence_min * 100.0,
            rule.confidence_max * 100.0
        );

        let window_display = match (rule.hour_start, rule.hour_end) {
            (Some(s), Some(e)) => format!("{s:02}:00–{e:02}:59"),
            _ => "<em class='any'>any time</em>".to_string(),
        };

        let action_badge = match &rule.action {
            AlertAction::Webhook { url, method, .. } => {
                let url_short = webhook_display(url);
                // Only a webhook has a cooldown to describe. "no cooldown" is
                // said in words, not left as a blank: it is the setting that
                // posts for every match.
                let cooldown = if rule.cooldown_secs == 0 {
                    "no cooldown".to_owned()
                } else {
                    format!("cooldown {}", format_cooldown(rule.cooldown_secs))
                };
                format!(
                    r#"<span class="badge badge-blue">{method}</span> <span class="url-frag">{}</span><div class="url-frag">{cooldown}</div>"#,
                    escape_html(&url_short)
                )
            }
            AlertAction::Log => r#"<span class="badge badge-yellow">Log</span>"#.to_string(),
            AlertAction::Suppress => r#"<span class="badge badge-red">Suppress</span>"#.to_string(),
        };

        let id = rule.id;
        write!(
            html,
            r##"<tr id="rule-row-{id}">
  <td><strong>{name}</strong></td>
  <td>{species_display}</td>
  <td class="nowrap">{conf_display}</td>
  <td class="nowrap">{window_display}</td>
  <td>{action_badge}</td>
  <td hx-post="/admin/rules/{id}/toggle"
      hx-swap="innerHTML"
      hx-target="this"
      class="toggle-cell"
      title="Click to toggle">{status_badge}</td>
  <td>
    <button class="btn btn-secondary btn-sm"
            hx-post="/admin/rules/{id}/test"
            hx-target="#rule-test-result"
            hx-swap="innerHTML"
            title="Fire this rule's action once, now">Test</button>
    <button class="btn btn-danger btn-sm"
            hx-post="/admin/rules/{id}/delete"
            hx-confirm="Delete rule '{name}'?"
            hx-target="#rule-row-{id}"
            hx-swap="outerHTML"
            data-confirm-action="hx-post"
            data-confirm-url="/admin/rules/{id}/delete"
            data-confirm-title="Delete rule"
            data-confirm-body="Delete rule '{name}'?"
            data-confirm-confirm-label="Delete"
            data-confirm-style="danger">Delete</button>
  </td>
</tr>"##,
            id = id,
            name = escape_html(&rule.name),
            species_display = species_display,
            conf_display = conf_display,
            window_display = window_display,
            action_badge = action_badge,
            status_badge = status_badge,
        )
        .unwrap_or_default();
    }

    html.push_str("</tbody></table>");
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The form asks in whole minutes and the database stores seconds; what
    /// reaches the table is the number typed times sixty, or a refusal.
    #[test]
    fn a_cooldown_is_whole_minutes_in_range_or_refused() {
        assert_eq!(cooldown_secs_from_form(Some("0")), Ok(0));
        assert_eq!(cooldown_secs_from_form(Some("5")), Ok(300));
        assert_eq!(cooldown_secs_from_form(Some(" 90 ")), Ok(5400));
        assert_eq!(
            cooldown_secs_from_form(Some(&MAX_COOLDOWN_MINUTES.to_string())),
            Ok(MAX_COOLDOWN_SECS)
        );
        // Absent is the protective default; it is not 0.
        assert_eq!(cooldown_secs_from_form(None), Ok(DEFAULT_COOLDOWN_SECS));
        assert_eq!(
            DEFAULT_COOLDOWN_MINUTES * SECS_PER_MINUTE,
            DEFAULT_COOLDOWN_SECS
        );

        let past = (MAX_COOLDOWN_MINUTES + 1).to_string();
        for bad in [
            "",
            "  ",
            "-1",
            "+5",
            "1.5",
            "1,5",
            "5m",
            "five",
            past.as_str(),
            "4294967296",
            "99999999999999999999",
        ] {
            let why = cooldown_secs_from_form(Some(bad)).expect_err(&format!(
                "{bad:?} must be refused, not clamped or defaulted"
            ));
            assert!(
                why.contains(&format!("0 to {MAX_COOLDOWN_MINUTES}")),
                "{bad:?}: the refusal must name the range: {why}"
            );
        }
    }

    /// What the list prints is what the table holds, in whole units.
    #[test]
    fn a_cooldown_is_shown_in_the_unit_that_loses_nothing() {
        assert_eq!(format_cooldown(300), "5 min");
        assert_eq!(format_cooldown(60), "1 min");
        assert_eq!(format_cooldown(3600), "1 h");
        assert_eq!(format_cooldown(7200), "2 h");
        // Not a whole minute (an imported value): seconds, not a rounded minute.
        assert_eq!(format_cooldown(90), "90 s");
        assert_eq!(format_cooldown(MAX_COOLDOWN_SECS), "168 h");
        assert_eq!(format_cooldown(0), "0 s");
    }

    #[test]
    fn a_webhook_is_shown_by_its_host_and_never_its_credentials() {
        assert_eq!(
            webhook_display("https://ntfy.sh/kxq-secret-topic"),
            "https://ntfy.sh/…"
        );
        assert_eq!(
            webhook_display("https://user:hunter2@hooks.example/x?token=abc"),
            "https://hooks.example/…"
        );
        assert_eq!(
            webhook_display("https://example.com"),
            "https://example.com"
        );
        assert_eq!(webhook_display("not a url"), "…");
        // A backslash is a path separator to a browser's URL parser.
        assert_eq!(
            webhook_display("https://h.example\\secret"),
            "https://h.example/…"
        );
    }

    #[test]
    fn a_webhook_host_is_cut_on_a_character_boundary() {
        // 70 two-byte characters: a byte slice at 60 would panic mid-character.
        let url = format!("https://{}/x", "\u{e9}".repeat(70));
        let out = webhook_display(&url);
        assert_eq!(
            out.chars().count(),
            "https://".len() + 60 + "/…".chars().count()
        );
    }

    // ── webhook authentication, from the form ───────────────────────────

    #[test]
    fn each_scheme_is_built_from_the_form_fields() {
        assert_eq!(
            webhook_auth_from_form(Some("bearer"), Some("tok_ABC"), None),
            Some(WebhookAuth::Bearer("tok_ABC".into()))
        );
        assert_eq!(
            webhook_auth_from_form(Some("basic"), Some("ada:hunter2"), None),
            Some(WebhookAuth::Basic {
                user: "ada".into(),
                password: "hunter2".into(),
            })
        );
        assert_eq!(
            webhook_auth_from_form(Some("header"), Some("k_XYZ"), Some("X-API-Key")),
            Some(WebhookAuth::Header {
                name: "X-API-Key".into(),
                value: "k_XYZ".into(),
            })
        );
    }

    #[test]
    fn a_half_filled_form_produces_no_credential_rather_than_an_empty_one() {
        // An empty or malformed `Authorization` header is not the same as
        // none: some servers reject it outright, and others count it as a
        // failed login attempt and lock the account after enough of them. The
        // form is three optional fields, so every partial combination is
        // reachable by an operator who changes the dropdown and saves.
        let cases: [(Option<&str>, Option<&str>, Option<&str>); 7] = [
            (None, None, None),                           // untouched
            (Some("bearer"), None, None),                 // scheme, no token
            (Some("bearer"), Some("   "), None),          // scheme, blank token
            (Some(""), Some("tok_ABC"), None),            // token, no scheme
            (Some("header"), Some("k_XYZ"), None),        // header value, no name
            (Some("header"), Some("k_XYZ"), Some(" ")),   // header name blank
            (Some("basic"), Some("no-colon-here"), None), // not user:password
        ];
        for (kind, value, header) in cases {
            assert_eq!(
                webhook_auth_from_form(kind, value, header),
                None,
                "{kind:?}/{value:?}/{header:?} should not produce a credential"
            );
        }
    }

    #[test]
    fn a_basic_password_containing_a_colon_is_kept_whole() {
        // Counterpart to the `no-colon-here` case above: the split is on the
        // first colon only, so a generated password with colons in it works.
        assert_eq!(
            webhook_auth_from_form(Some("basic"), Some("ada:a:b:c"), None),
            Some(WebhookAuth::Basic {
                user: "ada".into(),
                password: "a:b:c".into(),
            })
        );
    }

    #[test]
    fn an_unknown_scheme_produces_no_credential() {
        assert_eq!(
            webhook_auth_from_form(Some("oauth3"), Some("tok_ABC"), None),
            None
        );
    }

    #[test]
    fn the_rule_form_offers_every_scheme_the_dispatcher_implements() {
        // The dropdown and `webhook_auth_from_form` are edited separately; a
        // scheme in one and not the other is silently a no-op for the operator.
        let html = rules_body();
        for kind in ["bearer", "basic", "header"] {
            assert!(
                html.contains(&format!(r#"<option value="{kind}">"#)),
                "the form does not offer {kind}"
            );
            assert!(
                webhook_auth_from_form(Some(kind), Some("ada:secret"), Some("X-Api-Key")).is_some(),
                "the handler does not accept {kind}"
            );
        }
    }

    #[test]
    fn the_credential_field_is_not_a_plain_text_input() {
        // It is typed on a page an operator may well be screen-sharing while
        // asking for help, and browsers offer to save what they see in a text
        // input.
        let html = rules_body();
        let start = html
            .find(r#"<input id="action_webhook_auth_value""#)
            .expect("the credential field is rendered");
        let field = &html[start..start + html[start..].find('>').expect("unclosed tag")];
        assert!(
            field.contains(r#"type="password""#),
            "the credential field is not masked: {field}"
        );
    }

    #[test]
    fn the_header_name_field_is_hidden_by_script_not_by_a_style_attribute() {
        // `style-src` carries no 'unsafe-inline', so an inline style attribute
        // hiding this field would be dropped by CSP and the field would render
        // visible under every scheme — a silent failure, which is why
        // `inline_style_guard` exists. This pins the mechanism as well as the
        // outcome, because a reviewer adding a sibling field will copy
        // whatever is here.
        let html = rules_body();
        // Assembled rather than written out: `inline_style_guard` greps the
        // source for the literal and would flag this assertion itself.
        let inline_style = format!("{}=\"", "style");
        let tag_start = html
            .find(r#"<div id="webhook-header-name-field""#)
            .expect("the header-name field is rendered");
        let tag = &html[tag_start..tag_start + html[tag_start..].find('>').expect("unclosed tag")];
        assert!(
            !tag.contains(&inline_style),
            "the header-name field is hidden with an inline style: {tag}"
        );
        assert!(
            html.contains("syncHeaderNameField();"),
            "nothing sets the header-name field's initial visibility"
        );
    }

    // ── import planning ─────────────────────────────────────────────────

    /// A minimal rule set, as an operator would paste it.
    fn rule_set_json(rules: &str) -> String {
        format!(r#"{{"version":1,"redacted":true,"rules":[{rules}]}}"#)
    }

    #[test]
    fn one_bad_entry_does_not_discard_the_good_ones() {
        // These files are hand-edited and pasted. Losing nine working rules to
        // a tenth with a typo is a worse outcome than importing nine and
        // naming the tenth, and the operator cannot see which was which
        // afterwards if the whole paste is rejected.
        let json = rule_set_json(
            r#"{"name":"keep me","action":"log"},
               {"name":"","action":"log"},
               {"name":"broken","action":"webhook"},
               {"name":"keep me too","action":"suppress"}"#,
        );
        let (ready, _metrics, outcome) = plan_import(&json).expect("the set itself parses");
        assert_eq!(outcome.added, 2);
        assert_eq!(ready.len(), 2);
        assert_eq!(outcome.rejected.len(), 2);
        assert!(
            outcome.rejected.iter().any(|r| r.contains("broken")),
            "{:?}",
            outcome.rejected
        );
    }

    #[test]
    fn a_set_that_is_not_a_rule_set_is_refused_whole() {
        // Counterpart: partial success applies to *entries*, not to a file
        // that is not a rule set at all. Importing `{}` as zero rules would
        // report "Imported 0 rule(s)" and look like a successful no-op.
        assert!(plan_import("not json at all").is_err());
        assert!(plan_import(r#"{"nope":1}"#).is_err());
    }

    #[test]
    fn a_newer_format_version_is_refused_rather_than_half_read() {
        // serde's `default` attributes mean a future format would otherwise
        // import as a set of rules with every new field silently missing.
        let json = r#"{"version":99,"redacted":true,"rules":[{"name":"x","action":"log"}]}"#;
        let err = plan_import(json).expect_err("refused");
        assert!(err.contains("99"), "{err}");
    }

    #[test]
    fn the_current_version_is_accepted() {
        // Counterpart, so "refuse everything" would not pass the gate above.
        let json = rule_set_json(r#"{"name":"x","action":"log"}"#);
        assert_eq!(plan_import(&json).expect("accepted").2.added, 1);
    }

    #[test]
    fn an_oversized_rule_set_is_refused_before_parsing() {
        let oversized = format!(
            r#"{{"version":1,"redacted":true,"rules":[{{"name":"{}","action":"log"}}]}}"#,
            "a".repeat(MAX_IMPORT_JSON_BYTES)
        );
        let err = plan_import(&oversized).expect_err("oversized payload must be refused");
        assert!(err.contains("size limit"), "{err}");
    }

    #[test]
    fn a_rule_set_with_too_many_rules_is_refused() {
        let many = std::iter::repeat_n(r#"{"name":"r","action":"log"}"#, MAX_IMPORT_RULES + 1)
            .collect::<Vec<_>>()
            .join(",");
        let json = rule_set_json(&many);
        let err = plan_import(&json).expect_err("excessive rule count must be refused");
        assert!(err.contains("exceeding the maximum"), "{err}");
    }

    #[test]
    fn rules_needing_a_credential_are_named_not_just_counted() {
        // The operator has to go and re-enter them, so the message has to say
        // which. A count alone means opening every rule to find out.
        let json = rule_set_json(
            r#"{"name":"authed","action":"webhook","webhook_url":"https://x/y",
                "webhook_auth_kind":"bearer","webhook_auth_value":"***REDACTED***"},
               {"name":"open","action":"webhook","webhook_url":"https://x/z"}"#,
        );
        let (_, _metrics, outcome) = plan_import(&json).expect("parses");
        assert_eq!(outcome.added, 2);
        assert_eq!(outcome.needs_credential, ["authed"]);
    }

    #[test]
    fn the_import_summary_names_every_rule_that_needs_a_credential() {
        let outcome = ImportOutcome {
            added: 2,
            metric_added: 0,
            needs_credential: vec!["Owls at night".into(), "Kites".into()],
            needs_address: vec!["Herons".into()],
            rejected: vec!["rule \"x\" has unknown action \"y\"".into()],
        };
        let html = render_import_outcome(2, 0, &outcome);
        assert!(html.contains("Imported 2 rule(s)"), "{html}");
        assert!(html.contains("Owls at night"), "{html}");
        assert!(
            html.contains("switched off") && html.contains("Herons"),
            "{html}"
        );
        assert!(html.contains("Kites"), "{html}");
        assert!(html.contains("unknown action"), "{html}");
    }

    // ── test planning ───────────────────────────────────────────────────

    #[test]
    fn testing_a_webhook_rule_sends_an_unmistakably_synthetic_detection() {
        // A test firing into a shared channel must not read as a real record.
        let action = AlertAction::Webhook {
            url: "https://x/y".into(),
            method: "POST".into(),
            body_template: Some(r#"{"bird":"{{species}}","sci":"{{sci_name}}"}"#.into()),
            auth: None,
        };
        let TestPlan::Fire { url, method, body } = plan_test(&action) else {
            panic!("a webhook rule must fire");
        };
        assert_eq!(url, "https://x/y");
        assert_eq!(method, "POST");
        let body = body.expect("the template was rendered");
        assert!(body.contains(TEST_SPECIES), "{body}");
        assert!(body.contains("not a real bird"), "{body}");
        assert!(
            !body.contains("{{species}}"),
            "the template was not rendered"
        );
    }

    #[test]
    fn testing_a_log_or_suppress_rule_sends_nothing() {
        // Counterpart: a "test" that quietly did nothing and said "sent" would
        // be worse than one that says there is nothing to send.
        for action in [AlertAction::Log, AlertAction::Suppress] {
            let TestPlan::NothingToSend(msg) = plan_test(&action) else {
                panic!("{action:?} must not fire a request");
            };
            assert!(msg.contains("nothing to send"), "{msg}");
        }
    }

    #[test]
    fn a_webhook_rule_without_a_template_still_fires() {
        let action = AlertAction::Webhook {
            url: "https://x/y".into(),
            method: "POST".into(),
            body_template: None,
            auth: None,
        };
        let TestPlan::Fire { body, .. } = plan_test(&action) else {
            panic!("must fire");
        };
        assert_eq!(
            body, None,
            "an absent template must not become a rendered one"
        );
    }
}

// ---------------------------------------------------------------------------
// G-29: metric rules travel in the same file
// ---------------------------------------------------------------------------

#[cfg(test)]
mod metric_export_tests {
    use super::{ImportOutcome, plan_import, render_import_outcome};
    use birdnet_db::alert_rules::EXPORT_VERSION;

    /// A version-1 file, exactly as a station running the previous release
    /// wrote it: no `metric_rules` field at all.
    const VERSION_ONE: &str = r#"{
      "version": 1,
      "redacted": true,
      "rules": [
        {"name": "Owl at night", "action": "log", "confidence_min": 0.7, "confidence_max": 1.0}
      ]
    }"#;

    /// **The compatibility gate.** Bumping the version is only safe if the
    /// files already in operators' hands still import. A missing
    /// `metric_rules` has to read as "no metric rules", not as a parse
    /// failure that loses the detection rules too.
    ///
    /// Observed failing with `#[serde(default)]` removed from
    /// `RuleSet::metric_rules`: the whole file was rejected with
    /// "missing field `metric_rules`", taking the owl rule with it.
    #[test]
    fn a_file_written_before_metric_rules_existed_still_imports() {
        let (ready, metrics, outcome) =
            plan_import(VERSION_ONE).expect("a version-1 file must still parse");
        assert_eq!(ready.len(), 1, "the detection rule survives");
        assert!(metrics.is_empty(), "and there are simply no metric rules");
        assert_eq!(outcome.added, 1);
        assert_eq!(outcome.metric_added, 0);
        assert!(outcome.rejected.is_empty(), "{:?}", outcome.rejected);
    }

    /// The version exists so a newer file is refused with a message naming
    /// both numbers, rather than read as a set of rules with fields missing.
    #[test]
    fn a_file_from_a_newer_station_is_refused_by_version() {
        let json = format!(
            r#"{{"version": {}, "redacted": true, "rules": [], "metric_rules": []}}"#,
            EXPORT_VERSION + 1
        );
        let err = plan_import(&json).expect_err("a newer version must be refused");
        assert!(err.contains(&(EXPORT_VERSION + 1).to_string()), "{err}");
        assert!(err.contains(&EXPORT_VERSION.to_string()), "{err}");
    }

    /// The round trip that matters: a metric rule written out and read back is
    /// the same rule.
    ///
    /// Observed failing with `metric` serialised as the enum's `label()`
    /// instead of its `key()`: "Disk in use" came back as
    /// "not a measurement this station knows how to take".
    #[test]
    fn a_metric_rule_survives_the_round_trip() {
        let rule = birdnet_db::metric_rules::MetricRule {
            id: 7,
            name: "Disk filling".to_owned(),
            enabled: true,
            metric: birdnet_db::metric_rules::Metric::DiskPercent,
            comparison: birdnet_db::metric_rules::Comparison::Above,
            threshold: 85.0,
        };
        let set = birdnet_db::alert_rules::RuleSet {
            version: EXPORT_VERSION,
            redacted: true,
            rules: Vec::new(),
            metric_rules: vec![birdnet_db::metric_rules::to_export(&rule)],
        };
        let json = serde_json::to_string(&set).expect("serialise");
        let (_, metrics, outcome) = plan_import(&json).expect("parses");
        assert_eq!(metrics.len(), 1, "{:?}", outcome.rejected);
        let back = &metrics[0];
        assert_eq!(back.name, "Disk filling");
        assert_eq!(back.metric, birdnet_db::metric_rules::Metric::DiskPercent);
        assert_eq!(back.comparison, birdnet_db::metric_rules::Comparison::Above);
        assert!((back.threshold - 85.0).abs() < f64::EPSILON);
        assert!(back.enabled);
    }

    /// A metric this station does not implement is named, not silently
    /// dropped: a file from a newer station would otherwise import looking
    /// complete while missing the rules that mattered.
    ///
    /// Observed failing with `from_export` returning `Ok` on an unknown
    /// metric with a fallback: nothing was rejected and the rule count was
    /// wrong.
    #[test]
    fn an_unknown_metric_is_named_rather_than_dropped() {
        let json = r#"{
          "version": 2, "redacted": true, "rules": [],
          "metric_rules": [
            {"name": "From the future", "metric": "quantum_flux", "comparison": "above",
             "threshold": 1.0}
          ]
        }"#;
        let (_, metrics, outcome) = plan_import(json).expect("the set itself parses");
        assert!(metrics.is_empty());
        assert_eq!(outcome.metric_added, 0);
        assert_eq!(outcome.rejected.len(), 1, "{:?}", outcome.rejected);
        assert!(
            outcome.rejected[0].contains("quantum_flux"),
            "{:?}",
            outcome.rejected
        );
    }

    /// Partial success, the same rule the detection rules already follow: one
    /// unusable entry must not cost the operator the rest of the file.
    #[test]
    fn one_bad_metric_rule_does_not_discard_the_good_ones() {
        let json = r#"{
          "version": 2, "redacted": true,
          "rules": [{"name": "Owl", "action": "log", "confidence_min": 0.7, "confidence_max": 1.0}],
          "metric_rules": [
            {"name": "Good", "metric": "disk_pct", "comparison": "above", "threshold": 85.0},
            {"name": "Bad", "metric": "disk_pct", "comparison": "sideways", "threshold": 1.0},
            {"name": "Also good", "metric": "mem_pct", "comparison": "above",
             "threshold": 90.0}
          ]
        }"#;
        let (ready, metrics, outcome) = plan_import(json).expect("parses");
        assert_eq!(ready.len(), 1, "the detection rule is unaffected");
        assert_eq!(metrics.len(), 2, "both usable metric rules survive");
        assert_eq!(outcome.metric_added, 2);
        assert_eq!(outcome.rejected.len(), 1);
        assert!(
            outcome.rejected[0].contains("sideways"),
            "{:?}",
            outcome.rejected
        );
    }

    /// A rule that could never stop firing is refused on import exactly as it
    /// is on the form — an import must not be a way around validation.
    ///
    /// Observed failing with the `rule.validate()?` call removed from
    /// `from_export`: "disk above -1" was accepted.
    #[test]
    fn an_import_cannot_smuggle_past_validation() {
        let json = r#"{
          "version": 2, "redacted": true, "rules": [],
          "metric_rules": [
            {"name": "Fires for ever", "metric": "disk_pct", "comparison": "above",
             "threshold": -1.0}
          ]
        }"#;
        let (_, metrics, outcome) = plan_import(json).expect("parses");
        assert!(
            metrics.is_empty(),
            "a rule that never stops firing must not import"
        );
        assert_eq!(outcome.rejected.len(), 1, "{:?}", outcome.rejected);
        assert!(
            outcome.rejected[0].contains("for ever"),
            "{:?}",
            outcome.rejected
        );
    }

    /// The operator is told about both kinds, because they pasted one file and
    /// want to compare the counts against it.
    #[test]
    fn the_result_counts_both_kinds_when_there_are_both() {
        let outcome = ImportOutcome {
            added: 2,
            metric_added: 3,
            needs_credential: Vec::new(),
            needs_address: Vec::new(),
            rejected: Vec::new(),
        };
        let html = render_import_outcome(2, 3, &outcome);
        assert!(html.contains("2 detection rule(s)"), "{html}");
        assert!(html.contains("3 metric rule(s)"), "{html}");

        // With none, the sentence stays the one it always was.
        let plain = render_import_outcome(2, 0, &outcome);
        assert!(plain.contains("Imported 2 rule(s)"), "{plain}");
        assert!(!plain.contains("metric rule(s)"), "{plain}");
    }
}
